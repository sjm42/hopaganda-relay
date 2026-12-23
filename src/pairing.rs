// SPDX-License-Identifier: MIT
//! Pairing two relays over LoRa with a six-digit code. The relay to become the remote one shows the code, on its OLED
//! and its page, and an administrator types it on the bridge's page.
//!
//! The code is only the password of a key exchange (SPAKE2), so a recording of the packets does not reveal it, and
//! whoever does not know it has one guess. The remote relay shows a new code after every attempt that did not end in a
//! pairing, and stops after [`ATTEMPTS`] of them. Both ends prove to each other that they arrived at the same key
//! before either stores anything.
//!
//! The remote relay sends nothing before it hears a bridge call.
//!
//! ```text
//! call    b1 bridge(6)
//! offer   b2 bridge(6) remote(6) round
//! start   b3 bridge(6) remote(6) round share(33)
//! share   b4 bridge(6) remote(6) round share(33) proof(16)
//! finish  b5 bridge(6) remote(6) round proof(16)
//! done    b6 bridge(6) remote(6) round proof(16)
//! ```
use crate::{Error, Relay, Result, Store, lora::*, managed::Mode, radio::airtime_us};
use hmac::{Hmac, KeyInit, Mac};
use hopaganda_proto::DeviceId;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// How long a relay calls or listens, in milliseconds.
pub const WINDOW_MS: u64 = 300_000;
/// Codes a remote relay shows before it stops.
pub const ATTEMPTS: u8 = 3;
/// How long the result stays on the screen and the page.
const RESULT_MS: u64 = 60_000;
const CALL_EVERY_MS: u64 = 3000;
/// Remote relays answer a call in one of these slots, so that two of them seldom collide.
const SLOTS: u64 = 4;
const SLOT_MS: u64 = 400;
/// A relay that has not answered a call for this long is gone from the list.
const HEARD_MS: u64 = 30_000;
/// Tries of one packet, and what an answer may take beside its airtime. Another exchange may be under way meanwhile.
const TRIES: u8 = 5;
const ANSWER_MS: u64 = 1500;
/// A bridge that started and then fell silent has used up the code.
const SILENCE_MS: u64 = 30_000;

const CALL: u8 = 0xb1;
const OFFER: u8 = 0xb2;
const START: u8 = 0xb3;
const SHARE: u8 = 0xb4;
const FINISH: u8 = 0xb5;
const DONE: u8 = 0xb6;
const HEAD: usize = 14;
const SHARE_LEN: usize = 33;
const PROOF: usize = 16;

pub fn is_pairing_packet(packet: &[u8]) -> bool {
    matches!(packet.first(), Some(CALL..=DONE))
}

/// The two relays and the number of the code, which every packet but a call names.
#[derive(Copy, Clone, PartialEq, Debug)]
struct Round {
    bridge: DeviceId,
    remote: DeviceId,
    number: u8,
}

impl Round {
    fn packet(&self, kind: u8, parts: &[&[u8]]) -> Vec<u8> {
        let mut packet = [&[kind][..], &self.bridge.0, &self.remote.0, &[self.number]].concat();
        parts.iter().for_each(|part| packet.extend(*part));
        packet
    }

    /// Kind, round and content of a packet with one.
    fn parse(packet: &[u8]) -> Option<(u8, Self, &[u8])> {
        let (head, body) = packet.split_first_chunk::<HEAD>()?;
        let id = |at: usize| head[at..at + 6].try_into().ok().map(DeviceId);
        let round = Round {
            bridge: id(1)?,
            remote: id(7)?,
            number: head[13],
        };
        let len = match head[0] {
            OFFER => 0,
            START => SHARE_LEN,
            SHARE => SHARE_LEN + PROOF,
            FINISH | DONE => PROOF,
            _ => return None,
        };
        (body.len() == len).then_some((head[0], round, body))
    }

    fn exchange(&self, code: &str, bridge: bool) -> (Spake2<Ed25519Group>, Vec<u8>) {
        let password = Password::new([&[self.number], code.as_bytes()].concat());
        let (a, b) = (Identity::new(&self.bridge.0), Identity::new(&self.remote.0));
        if bridge {
            Spake2::start_a(&password, &a, &b)
        } else {
            Spake2::start_b(&password, &a, &b)
        }
    }

    fn keys(self, exchange: Spake2<Ed25519Group>, share: &[u8]) -> Option<Keys> {
        let secret = exchange.finish(share).ok()?;
        Some(Keys { secret, round: self })
    }
}

/// What both ends know once the code matched, and only then the same.
struct Keys {
    secret: Vec<u8>,
    round: Round,
}

impl Keys {
    fn derive(&self, label: &[u8]) -> [u8; 32] {
        let Ok(mut mac) = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.secret) else {
            return [0; 32];
        };
        mac.update(b"hopaganda lora pairing 1 ");
        mac.update(label);
        mac.update(&self.round.packet(0, &[]));
        mac.finalize().into_bytes().into()
    }

    fn proof(&self, kind: u8) -> Vec<u8> {
        self.derive(&[b'p', kind])[..PROOF].to_vec()
    }

    fn proves(&self, kind: u8, proof: &[u8]) -> bool {
        same(&self.proof(kind), proof)
    }

    fn link(&self, role: Role) -> LinkConfig {
        let peer = match role {
            Role::Bridge => self.round.remote,
            Role::Remote => self.round.bridge,
        };
        LinkConfig::new(role, peer, &self.derive(b"link key"))
    }
}

/// Why there is no pairing, or not yet.
#[derive(Copy, Clone, PartialEq, Debug)]
enum Trouble {
    WrongCode,
    NoAnswer,
    Storage,
}

impl Trouble {
    fn name(self) -> &'static str {
        match self {
            Trouble::WrongCode => "wrong_code",
            Trouble::NoAnswer => "no_answer",
            Trouble::Storage => "storage",
        }
    }
}

/// The end both kinds of relay share: a pairing agreed on, for the main task to store, and what became of it.
#[derive(Default)]
struct Outcome {
    agreed: Option<LinkConfig>,
    stored: Option<DeviceId>,
    /// When the pairing was stored or given up.
    at: Option<u64>,
}

/// A pairing under way, or its result for a while. In RAM only.
pub struct Pairing {
    me: DeviceId,
    until: u64,
    end: End,
    outcome: Outcome,
    trouble: Option<Trouble>,
}

enum End {
    Bridge(Caller),
    Remote(Listener),
}

/// The bridge's end.
#[derive(Default)]
struct Caller {
    call_at: u64,
    found: Vec<Found>,
    attempt: Option<Attempt>,
    /// Whether the remote relay said that it has stored the pairing.
    confirmed: bool,
}

struct Found {
    relay: DeviceId,
    number: u8,
    rssi_dbm: i16,
    at: u64,
}

struct Attempt {
    round: Round,
    step: Step,
    tries: u8,
    at: u64,
}

enum Step {
    /// The radio task computes the first packet.
    Code(String),
    Start(Spake2<Ed25519Group>, Vec<u8>),
    Finish(Keys, Vec<u8>),
}

/// The remote relay's end.
struct Listener {
    seed: [u8; 32],
    number: u8,
    /// The bridge heard last.
    bridge: Option<DeviceId>,
    offer_at: Option<u64>,
    attempt: Option<Answered>,
    /// The packet that says the pairing is stored, and the one it answers.
    done: Option<(Vec<u8>, Vec<u8>)>,
    said: bool,
}

struct Answered {
    start: Vec<u8>,
    share: Vec<u8>,
    keys: Keys,
    until: u64,
}

impl Listener {
    fn random(&self, label: u8, number: u8) -> u32 {
        let digest: [u8; 32] = Sha256::digest([&self.seed[..], &[label, number]].concat()).into();
        u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]])
    }

    fn code(&self) -> String {
        format!("{:06}", self.random(0, self.number) % 1_000_000)
    }

    /// This code is used up.
    fn next_code(&mut self) {
        self.attempt = None;
        self.number += 1;
    }

    fn gave_up(&self) -> bool {
        self.number >= ATTEMPTS
    }
}

impl Pairing {
    fn new(me: DeviceId, role: Role, now: u64, seed: [u8; 32]) -> Self {
        let end = match role {
            Role::Bridge => End::Bridge(Caller::default()),
            Role::Remote => End::Remote(Listener {
                seed,
                number: 0,
                bridge: None,
                offer_at: None,
                attempt: None,
                done: None,
                said: false,
            }),
        };
        Pairing {
            me,
            until: now + WINDOW_MS,
            end,
            outcome: Outcome::default(),
            trouble: None,
        }
    }

    /// Between the first packet with the code and the pairing.
    fn attempting(&self) -> bool {
        match &self.end {
            End::Bridge(caller) => caller.attempt.is_some(),
            End::Remote(listener) => listener.attempt.is_some(),
        }
    }

    /// Whether the relay still tries to pair at `now`.
    fn open(&self, now: u64) -> bool {
        let gave_up = matches!(&self.end, End::Remote(listener) if listener.gave_up());
        self.outcome.at.is_none()
            && !gave_up
            && (now < self.until || self.attempting() || self.outcome.agreed.is_some())
    }

    /// Whether there is nothing left to show.
    fn stale(&self, now: u64) -> bool {
        !self.open(now) && now >= self.outcome.at.unwrap_or(self.until).min(self.until) + RESULT_MS
    }

    /// The packet to send now, if any.
    fn poll(&mut self, now: u64) -> Option<Vec<u8>> {
        if self.outcome.at.is_none() && matches!(&self.end, End::Remote(listener) if listener.gave_up()) {
            self.outcome.at = Some(now);
        }
        let open = self.open(now);
        match &mut self.end {
            End::Bridge(caller) => {
                caller.found.retain(|found| now < found.at + HEARD_MS);
                if !open || self.outcome.agreed.is_some() {
                    return None;
                }
                if let Some(attempt) = &mut caller.attempt {
                    if now < attempt.at {
                        return None;
                    }
                    if let Step::Code(code) = &attempt.step {
                        let (exchange, share) = attempt.round.exchange(code, true);
                        attempt.step = Step::Start(exchange, attempt.round.packet(START, &[&share]));
                    }
                    attempt.tries += 1;
                    if attempt.tries <= TRIES {
                        let (Step::Start(_, packet) | Step::Finish(_, packet)) = &attempt.step else {
                            return None;
                        };
                        let longest = airtime_us(HEAD + SHARE_LEN + PROOF);
                        attempt.at = now + (airtime_us(packet.len()) + longest) / 1000 + ANSWER_MS;
                        return Some(packet.clone());
                    }
                    // The remote relay proved that it has the key. If it took the last packet but its answer got lost,
                    // it is paired by now. If not, it shows a new code.
                    if let Step::Finish(keys, _) = &attempt.step {
                        self.outcome.agreed = Some(keys.link(Role::Bridge));
                    } else {
                        self.trouble = Some(Trouble::NoAnswer);
                    }
                    caller.attempt = None;
                    return None;
                }
                (now >= caller.call_at).then(|| {
                    caller.call_at = now + CALL_EVERY_MS;
                    [&[CALL][..], &self.me.0].concat()
                })
            }
            End::Remote(listener) => {
                if self.outcome.stored.is_some() && !std::mem::replace(&mut listener.said, true) {
                    return listener.done.as_ref().map(|(_, done)| done.clone());
                }
                if listener.attempt.as_ref().is_some_and(|attempt| now >= attempt.until) {
                    listener.next_code();
                    self.trouble = Some(Trouble::NoAnswer);
                }
                if !open || self.outcome.agreed.is_some() || listener.gave_up() || listener.attempt.is_some() {
                    return None;
                }
                listener.offer_at.take_if(|at| now >= *at)?;
                let round = Round {
                    bridge: listener.bridge?,
                    remote: self.me,
                    number: listener.number,
                };
                Some(round.packet(OFFER, &[]))
            }
        }
    }

    /// Take a packet. Returns the answer, if there is one at once.
    fn packet(&mut self, packet: &[u8], rssi_dbm: i16, now: u64) -> Option<Vec<u8>> {
        let open = self.open(now) && self.outcome.agreed.is_none();
        match &mut self.end {
            End::Bridge(caller) => {
                let (kind, round, body) = Round::parse(packet)?;
                if round.bridge != self.me || !open {
                    return None;
                }
                if kind == OFFER {
                    caller.found.retain(|found| found.relay != round.remote);
                    if caller.found.len() < MAX_REMOTES {
                        caller.found.push(Found {
                            relay: round.remote,
                            number: round.number,
                            rssi_dbm,
                            at: now,
                        });
                    }
                    return None;
                }
                let attempt = caller.attempt.take_if(|attempt| attempt.round == round)?;
                match (kind, attempt.step) {
                    (SHARE, Step::Start(exchange, _)) => {
                        let (share, proof) = body.split_at(SHARE_LEN);
                        let keys = round.keys(exchange, share);
                        let Some(keys) = keys else {
                            self.trouble = Some(Trouble::NoAnswer);
                            return None;
                        };
                        let finish = round.packet(FINISH, &[&keys.proof(FINISH)]);
                        if keys.proves(SHARE, proof) {
                            let answer = airtime_us(finish.len()) + airtime_us(HEAD + PROOF);
                            caller.attempt = Some(Attempt {
                                round,
                                step: Step::Finish(keys, finish.clone()),
                                tries: 1,
                                at: now + answer / 1000 + ANSWER_MS,
                            });
                        } else {
                            // The remote relay learns from this packet that the code was wrong.
                            self.trouble = Some(Trouble::WrongCode);
                            caller.found.retain(|found| found.relay != round.remote);
                        }
                        Some(finish)
                    }
                    (DONE, Step::Finish(keys, _)) if keys.proves(DONE, body) => {
                        self.outcome.agreed = Some(keys.link(Role::Bridge));
                        caller.confirmed = true;
                        None
                    }
                    (_, step) => {
                        caller.attempt = Some(Attempt { step, ..attempt });
                        None
                    }
                }
            }
            End::Remote(listener) => {
                if let Some((finish, done)) = &listener.done
                    && self.outcome.stored.is_some()
                    && finish == packet
                {
                    return Some(done.clone());
                }
                if !open {
                    return None;
                }
                if let Some((&CALL, bridge)) = packet.split_first() {
                    listener.bridge = Some(DeviceId(bridge.try_into().ok()?));
                    let slot = u64::from(listener.random(1, now as u8)) % SLOTS;
                    listener.offer_at = Some(now + slot * SLOT_MS);
                    return None;
                }
                let (kind, round, body) = Round::parse(packet)?;
                if (round.remote, round.number) != (self.me, listener.number) {
                    return None;
                }
                match (kind, &listener.attempt) {
                    // The answer got lost. Anything else than the same packet would be a second guess at this code.
                    (START, Some(attempt)) => (attempt.start == packet).then(|| attempt.share.clone()),
                    (START, None) => {
                        let (exchange, share) = round.exchange(&listener.code(), false);
                        let Some(keys) = round.keys(exchange, body) else {
                            listener.next_code();
                            return None;
                        };
                        let share = round.packet(SHARE, &[&share, &keys.proof(SHARE)]);
                        listener.attempt = Some(Answered {
                            start: packet.to_vec(),
                            share: share.clone(),
                            keys,
                            until: now + SILENCE_MS,
                        });
                        Some(share)
                    }
                    (FINISH, Some(attempt)) if attempt.keys.round == round => {
                        if attempt.keys.proves(FINISH, body) {
                            let done = round.packet(DONE, &[&attempt.keys.proof(DONE)]);
                            listener.done = Some((packet.to_vec(), done));
                            self.outcome.agreed = Some(attempt.keys.link(Role::Remote));
                            listener.attempt = None;
                        } else {
                            self.trouble = Some(Trouble::WrongCode);
                            listener.next_code();
                            // Tell the bridge the number of the new code.
                            listener.offer_at = Some(now);
                        }
                        None
                    }
                    _ => None,
                }
            }
        }
    }

    fn json(&self, now: u64) -> Value {
        let open = self.open(now);
        let peer = self.outcome.stored;
        let mut value = json!({
            "state":match (&self.end, open) {
                _ if peer.is_some() => "paired",
                (_, false) => "ended",
                _ if self.attempting() || self.outcome.agreed.is_some() => "checking",
                (End::Bridge(_), _) => "calling",
                (End::Remote(listener), _) if listener.bridge.is_some() => "code",
                (End::Remote(_), _) => "listening",
            },
            "left_s":if open { self.until.saturating_sub(now) / 1000 } else { 0 },
            "trouble":self.trouble.map(Trouble::name),"peer":peer
        });
        match &self.end {
            End::Bridge(caller) => {
                let heard = |found: &Found| json!({"relay":found.relay,"rssi_dbm":found.rssi_dbm});
                value["role"] = "bridge".into();
                value["found"] = caller.found.iter().map(heard).collect();
                value["confirmed"] = caller.confirmed.into();
            }
            End::Remote(listener) => {
                value["role"] = "remote".into();
                if open && listener.bridge.is_some() && listener.attempt.is_none() {
                    value["code"] = listener.code().into();
                }
            }
        }
        value
    }

    /// The remote relay's screen, 21 characters wide.
    fn screen(&self, now: u64) -> Option<String> {
        let End::Remote(listener) = &self.end else {
            return None;
        };
        let own = self.me.to_string()[6..].to_owned();
        if let Some(peer) = self.outcome.stored {
            return Some(format!(
                "PAIRED OVER LORA\n\nThis relay {own}\nwith relay  {}",
                &peer.to_string()[6..]
            ));
        }
        Some(if !self.open(now) {
            let why = match self.trouble {
                Some(Trouble::Storage) => "Cannot store it",
                Some(Trouble::WrongCode) if listener.gave_up() => "Three wrong codes",
                _ if listener.bridge.is_none() => "No relay called",
                _ => "Time is up",
            };
            format!("NOT PAIRED\n\n{why}\n\nHold BOOT 3s\nto try again")
        } else if listener.attempt.is_some() || self.outcome.agreed.is_some() {
            format!("LORA PAIRING\nThis relay {own}\n\nChecking the code.\nPlease wait")
        } else if listener.bridge.is_some() {
            let again = if self.trouble.is_some() { "New code" } else { "Code" };
            format!(
                "LORA PAIRING\nThis relay {own}\n\n{again} {}\n\nType it on the page\nof the other relay",
                listener.code()
            )
        } else {
            format!("LORA PAIRING\nThis relay {own}\n\nWaiting for a call.\nStart pairing on the\nother relay's page")
        })
    }
}

impl<S: Store> Relay<S> {
    /// Whether this relay may pair over LoRa in that role.
    pub fn can_pair_radio(&self, role: Role) -> Result<()> {
        let links = self.radio_links();
        match role {
            Role::Bridge if !self.radio_enabled() => Err(Error::RadioOff),
            Role::Bridge if links.len() >= MAX_REMOTES || links.iter().any(|l| l.role == Role::Remote) => {
                Err(Error::Paired)
            }
            Role::Remote if !links.is_empty() => Err(Error::Paired),
            Role::Remote if !matches!(self.mode(), Mode::Standalone | Mode::Decommissioned) => Err(Error::Managed),
            _ => Ok(()),
        }
    }

    /// Start pairing over LoRa, as the bridge or as the remote relay.
    pub fn start_radio_pairing(&mut self, role: Role, now: u64) -> Result<()> {
        self.can_pair_radio(role)?;
        let seed = self.random_bytes();
        self.pairing = Some(Pairing::new(self.id, role, now, seed));
        Ok(())
    }

    pub fn stop_radio_pairing(&mut self) {
        self.pairing = None;
    }

    /// Bridge: `relay` shows this code.
    pub fn enter_radio_code(&mut self, relay: DeviceId, code: &str, now: u64) -> Result<()> {
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Settings);
        }
        let pairing = self.pairing.as_mut().filter(|p| p.open(now)).ok_or(Error::NotFound)?;
        let End::Bridge(caller) = &mut pairing.end else {
            return Err(Error::NotFound);
        };
        if caller.attempt.is_some() || pairing.outcome.agreed.is_some() {
            return Err(Error::Busy);
        }
        let found = caller.found.iter().find(|found| found.relay == relay);
        let round = Round {
            bridge: self.id,
            remote: relay,
            number: found.ok_or(Error::NotFound)?.number,
        };
        pairing.trouble = None;
        caller.attempt = Some(Attempt {
            round,
            step: Step::Code(code.into()),
            tries: 0,
            at: now,
        });
        Ok(())
    }

    /// Whether the radio is needed for pairing, though the configuration may not ask for it yet.
    pub fn radio_pairing_open(&self, now: u64) -> bool {
        self.pairing.as_ref().is_some_and(|p| p.open(now))
    }

    /// Whether nothing else should use the radio for the moment.
    pub fn radio_pairing_busy(&self) -> bool {
        self.pairing.as_ref().is_some_and(Pairing::attempting)
    }

    pub fn radio_pairing_poll(&mut self, now: u64) -> Option<Vec<u8>> {
        self.pairing.as_mut()?.poll(now)
    }

    pub fn radio_pairing_packet(&mut self, packet: &[u8], rssi_dbm: i16, now: u64) -> Option<Vec<u8>> {
        self.pairing.as_mut()?.packet(packet, rssi_dbm, now)
    }

    /// Store a pairing that both relays agreed on. A remote relay turns its radio on for good. Returns all pairings, for
    /// the radio to take over.
    pub fn store_radio_pairing(&mut self, now: u64) -> Option<Vec<LinkConfig>> {
        if self.pairing.as_ref().is_some_and(|p| p.stale(now)) {
            self.pairing = None;
        }
        let link = self.pairing.as_mut()?.outcome.agreed.take()?;
        let (peer, role) = (link.peer.parse().ok()?, link.role);
        let mut stored = self.add_radio_link(link);
        if role == Role::Remote && stored.is_ok() {
            stored = self.store.set_radio_enabled(true);
            if stored.is_err() {
                let _ = self.remove_radio_link(peer, now / 1000);
            }
        }
        let pairing = self.pairing.as_mut()?;
        pairing.outcome.at = Some(now);
        if stored.is_err() {
            pairing.trouble = Some(Trouble::Storage);
            return None;
        }
        pairing.outcome.stored = Some(peer);
        pairing.trouble = None;
        let what = match role {
            Role::Bridge => "its bridge",
            Role::Remote => "its remote relay",
        };
        self.event(now / 1000, format!("Paired over LoRa with relay {peer}, as {what}"));
        Some(self.radio_links())
    }

    pub fn radio_pairing_json(&self, now: u64) -> Value {
        self.pairing.as_ref().map_or(Value::Null, |p| p.json(now))
    }

    /// What the remote relay's OLED shows while it pairs.
    pub fn radio_pairing_screen(&self, now: u64) -> Option<String> {
        self.pairing.as_ref()?.screen(now)
    }
}

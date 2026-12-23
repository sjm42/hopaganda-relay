// SPDX-License-Identifier: MIT
//! Content over LoRa from a bridge relay to its remote ones, an experiment. Everything here is portable and does no
//! input or output of its own: the radio task sends and receives for it.
//!
//! The bridge shares a 256-bit key with each remote relay and has a session of its own with each. The bridge starts a session with an authenticated handshake in which both
//! contribute a random nonce, so the session keys are new each time and nothing recorded earlier is accepted. Nothing
//! needs to be stored: a relay that restarted no longer answers, and the bridge starts a new session.
//!
//! In a session the bridge first asks whether the remote relay holds the same content, by digest. If not, it sends the
//! content record, compressed, in up to 32 pieces, and the remote relay answers the last one with the pieces it has.
//!
//! ```text
//! hello    a1 bridge(6) remote(6) nonce(8) tag(8)
//! welcome  a2 bridge(6) remote(6) nonce(8) tag(8)
//! data     a3 session(2) counter(2) encrypted tag(8)
//! ```
use crate::{
    Content, Error, Message, Relay, Result, Store, Target,
    radio::{MAX_PACKET, POWER_DBM, Signal, airtime_us},
    wire,
};
use aes::Aes128;
use ccm::{
    Ccm, KeyInit,
    aead::{Aead, Payload},
    consts::{U8, U13},
};
use hmac::{Hmac, Mac};
use hopaganda_proto::DeviceId;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::fmt;

type Cipher = Ccm<Aes128, U8, U13>;
pub type Nonce = [u8; 8];
pub type Digest = [u8; 8];

const HELLO: u8 = 0xa1;
const WELCOME: u8 = 0xa2;
const DATA: u8 = 0xa3;
/// The first byte of a packet within a session.
pub const PACKET_KIND: u8 = DATA;
const TAG: usize = 8;
const HANDSHAKE_LEN: usize = 1 + 6 + 6 + 8 + TAG;
const HEADER: usize = 5;
/// Kind, exchange, index and count, before the bytes of a piece.
const PIECE_HEADER: usize = 4;
pub const MAX_PIECE: usize = MAX_PACKET - HEADER - TAG - PIECE_HEADER;
const MAX_PIECES: usize = 32;
const PLAIN: u8 = 0;
const DEFLATED: u8 = 1;

const CHECK: u8 = 0x01;
const PIECE: u8 = 0x02;
const STATUS: u8 = 0x81;
const ACK: u8 = 0x82;
/// In a piece's index: answer this one.
const ANSWER: u8 = 0x80;

/// Remote relays of one bridge.
pub const MAX_REMOTES: usize = 8;

/// Tries of one packet before the bridge concludes that the session is gone.
const TRIES: u8 = 5;
/// Sessions tried within one exchange.
const SESSIONS: u8 = 2;
/// What an answer may take beside its airtime.
const ANSWER_MS: u64 = 400;
/// More for the remote relay to store content.
const STORE_MS: u64 = 2500;

#[derive(Serialize, Deserialize, Copy, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Sends its content to the other relay.
    Bridge,
    /// Takes its content from the other relay.
    Remote,
}

/// The pairing with one other relay. A relay has several as a bridge, or a single one as a remote relay. They are stored
/// apart from the settings record so that older firmware still reads that.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LinkConfig {
    pub role: Role,
    /// The other relay's device ID.
    #[serde(default)]
    pub peer: String,
    /// The shared key, 64 hex digits.
    key: String,
    #[serde(default = "full_power")]
    pub power_dbm: i8,
    /// How often the bridge checks the remote relay's content.
    #[serde(default = "default_interval")]
    pub interval_s: u32,
    /// Most content bytes in one packet.
    #[serde(default = "default_piece")]
    pub piece: u8,
    /// Development: ignore this share of the packets received, to test repeats.
    #[serde(default)]
    pub drop_percent: u8,
}

fn full_power() -> i8 {
    *POWER_DBM.end()
}
fn default_interval() -> u32 {
    300
}
fn default_piece() -> u8 {
    MAX_PIECE as u8
}

// Never print the key.
impl fmt::Debug for LinkConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LinkConfig({:?} {})", self.role, self.peer)
    }
}

impl LinkConfig {
    /// The pairing with `peer` that `body` asks for. The body may leave the peer out.
    pub fn parse(peer: DeviceId, body: &[u8]) -> Result<Self> {
        let mut config: Self = serde_json::from_slice(body)?;
        if !config.peer.is_empty() && config.peer.parse() != Ok(peer) {
            return Err(Error::Settings);
        }
        config.peer = peer.to_string();
        config.checked()
    }

    fn checked(self) -> Result<Self> {
        let config = self;
        config.peer.parse::<DeviceId>().map_err(|_| Error::Settings)?;
        let fits = POWER_DBM.contains(&config.power_dbm)
            && (10..=86_400).contains(&config.interval_s)
            && (16..=MAX_PIECE).contains(&config.piece.into())
            && config.drop_percent <= 90;
        if !fits || config.secret().is_none() {
            return Err(Error::Settings);
        }
        Ok(config)
    }

    fn secret(&self) -> Option<[u8; 32]> {
        crate::backup::unhex(&self.key).ok()?.try_into().ok()
    }

    /// The configuration without its key.
    pub fn sanitized(&self) -> Result<serde_json::Value> {
        let mut value = serde_json::to_value(self)?;
        if let Some(map) = value.as_object_mut() {
            map.remove("key");
        }
        Ok(value)
    }

    fn pair(&self, me: DeviceId) -> Option<Pair> {
        let peer = self.peer.parse().ok().filter(|peer| *peer != me)?;
        let (bridge, remote) = match self.role {
            Role::Bridge => (me, peer),
            Role::Remote => (peer, me),
        };
        Some(Pair {
            key: self.secret()?,
            bridge,
            remote,
        })
    }
}

#[derive(Clone)]
struct Pair {
    key: [u8; 32],
    bridge: DeviceId,
    remote: DeviceId,
}

impl Pair {
    fn mac(&self, label: &[u8], parts: &[&[u8]]) -> [u8; 32] {
        // HMAC takes keys of any length.
        let Ok(mut mac) = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.key) else {
            return [0; 32];
        };
        mac.update(b"hopaganda lora 1 ");
        mac.update(label);
        mac.update(&self.bridge.0);
        mac.update(&self.remote.0);
        for part in parts {
            mac.update(part);
        }
        mac.finalize().into_bytes().into()
    }

    /// The packet up to its tag, and the tag.
    fn handshake(&self, kind: u8, nonce: &Nonce, tag: &[u8; 32]) -> Vec<u8> {
        [&[kind][..], &self.bridge.0, &self.remote.0, nonce, &tag[..TAG]].concat()
    }

    fn hello(&self, bridge_nonce: &Nonce) -> Vec<u8> {
        self.handshake(HELLO, bridge_nonce, &self.mac(b"hello", &[bridge_nonce]))
    }

    fn welcome(&self, bridge_nonce: &Nonce, remote_nonce: &Nonce) -> Vec<u8> {
        let tag = self.mac(b"welcome", &[bridge_nonce, remote_nonce]);
        self.handshake(WELCOME, remote_nonce, &tag)
    }

    /// The nonce of a handshake packet for this pair, not yet authenticated.
    fn nonce(&self, kind: u8, packet: &[u8]) -> Option<Nonce> {
        let addressed = packet.len() == HANDSHAKE_LEN
            && packet[0] == kind
            && packet[1..7] == self.bridge.0
            && packet[7..13] == self.remote.0;
        addressed.then(|| packet[13..21].try_into().ok()).flatten()
    }

    fn session(&self, bridge_nonce: &Nonce, remote_nonce: &Nonce, role: Role) -> Session {
        let keys = self.mac(b"keys", &[bridge_nonce, remote_nonce]);
        let id = self.mac(b"session", &[bridge_nonce, remote_nonce]);
        let (down, up) = keys.split_at(16);
        let cipher = |key: &[u8]| Cipher::new_from_slice(key).ok();
        let (send, receive) = match role {
            Role::Bridge => (cipher(down), cipher(up)),
            Role::Remote => (cipher(up), cipher(down)),
        };
        Session {
            id: [id[0], id[1]],
            send,
            receive,
            sent: 0,
            received: 0,
        }
    }
}

/// Compare without revealing by the time taken how much matched.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// One direction's key each. The counter never repeats within a session, so neither does the cipher's nonce.
struct Session {
    id: [u8; 2],
    send: Option<Cipher>,
    receive: Option<Cipher>,
    sent: u16,
    received: u16,
}

impl Session {
    fn nonce(counter: u16) -> [u8; 13] {
        let mut nonce = [0; 13];
        nonce[..2].copy_from_slice(&counter.to_le_bytes());
        nonce
    }

    /// The packet for `plain`; none once the counter has run out.
    fn seal(&mut self, plain: &[u8]) -> Option<Vec<u8>> {
        self.sent = self.sent.checked_add(1)?;
        let mut packet = vec![DATA, self.id[0], self.id[1]];
        packet.extend(self.sent.to_le_bytes());
        let payload = Payload {
            msg: plain,
            aad: &packet,
        };
        let sealed = self
            .send
            .as_ref()?
            .encrypt(&Self::nonce(self.sent).into(), payload)
            .ok()?;
        packet.extend(sealed);
        Some(packet)
    }

    /// The content of a packet that belongs to this session and is newer than every one before.
    fn open(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        let (header, sealed) = packet.split_first_chunk::<HEADER>()?;
        let counter = u16::from_le_bytes([header[3], header[4]]);
        if header[0] != DATA || header[1..3] != self.id || counter <= self.received {
            return None;
        }
        let payload = Payload {
            msg: sealed,
            aad: header,
        };
        let plain = self
            .receive
            .as_ref()?
            .decrypt(&Self::nonce(counter).into(), payload)
            .ok()?;
        self.received = counter;
        Some(plain)
    }
}

/// The record as sent: compressed if that makes it shorter. The first byte says which.
fn pack(record: &[u8]) -> Vec<u8> {
    let deflated = miniz_oxide::deflate::compress_to_vec(record, 9);
    let (kind, bytes) = if deflated.len() < record.len() {
        (DEFLATED, deflated.as_slice())
    } else {
        (PLAIN, record)
    };
    [&[kind], bytes].concat()
}

fn unpack(packed: &[u8]) -> Result<Vec<u8>> {
    match packed.split_first() {
        Some((&PLAIN, record)) => Ok(record.to_vec()),
        Some((&DEFLATED, bytes)) => miniz_oxide::inflate::decompress_to_vec_with_limit(bytes, wire::MAX_RECORD_BYTES)
            .map_err(|_| Error::Malformed),
        _ => Err(Error::Malformed),
    }
}

/// How the other relay heard the packet it answers.
fn signal_bytes(signal: Signal) -> [u8; 3] {
    let [low, high] = signal.rssi_dbm.to_le_bytes();
    [low, high, signal.snr_quarters as u8]
}

fn signal(bytes: &[u8]) -> Option<Signal> {
    let &[low, high, snr] = bytes else { return None };
    Some(Signal {
        rssi_dbm: i16::from_le_bytes([low, high]),
        snr_quarters: snr as i8,
    })
}

/// The bridge's clock, sent with every check: a remote relay without Wi-Fi has no other, and its displays need one.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Clock {
    /// Milliseconds since the Unix epoch.
    pub utc_ms: u64,
    /// Local time's offset east of UTC, in minutes.
    pub offset_min: i16,
}

impl Clock {
    const LEN: usize = 8;

    fn bytes(self) -> [u8; Self::LEN] {
        let [a, b, c, d, e, f, _, _] = self.utc_ms.to_le_bytes();
        let [low, high] = self.offset_min.to_le_bytes();
        [a, b, c, d, e, f, low, high]
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let &[a, b, c, d, e, f, low, high] = bytes else {
            return None;
        };
        Some(Clock {
            utc_ms: u64::from_le_bytes([a, b, c, d, e, f, 0, 0]),
            offset_min: i16::from_le_bytes([low, high]),
        })
    }
}

/// Content for the remote relay: its record, packed, and the digest of what it says.
#[derive(Clone)]
pub struct Outgoing {
    pub record: Vec<u8>,
    pub digest: Digest,
}

/// What the radio is to do next for an exchange.
#[derive(PartialEq, Debug)]
pub enum Step {
    Send(Vec<u8>),
    /// Listen this many milliseconds and hand over packets; then call [`Bridge::timeout`].
    Listen(u64),
    Done(End),
}

#[derive(PartialEq, Debug, Copy, Clone)]
pub enum End {
    /// The remote relay already held this content.
    Same,
    /// It has stored it.
    Stored,
    /// It got it and refused it.
    Refused,
    NoAnswer,
}

#[derive(PartialEq, Copy, Clone)]
enum State {
    Hello,
    Check,
    /// Sending the piece at this position of `missing`.
    Piece(usize),
    Done(End),
}

/// The bridge's end of the link.
pub struct Bridge {
    pair: Pair,
    piece: usize,
    session: Option<Session>,
    nonce: Nonce,
    outgoing: Outgoing,
    exchange: u8,
    state: State,
    /// The packet for the state has been sent: listen for its answer.
    waiting: bool,
    tries: u8,
    sessions: u8,
    /// Pieces the remote relay does not have yet.
    missing: Vec<u8>,
    /// Packets sent again and sessions started since the start.
    pub repeats: u32,
    pub handshakes: u32,
    /// How the remote relay last heard this one.
    pub heard: Option<Signal>,
}

impl Bridge {
    pub fn new(me: DeviceId, config: &LinkConfig) -> Option<Self> {
        Some(Self {
            pair: config.pair(me)?,
            piece: config.piece.into(),
            session: None,
            nonce: [0; 8],
            outgoing: Outgoing {
                record: Vec::new(),
                digest: [0; 8],
            },
            exchange: 0,
            state: State::Done(End::NoAnswer),
            waiting: false,
            tries: 0,
            sessions: 0,
            missing: Vec::new(),
            repeats: 0,
            handshakes: 0,
            heard: None,
        })
    }

    pub fn remote(&self) -> DeviceId {
        self.pair.remote
    }

    /// Start an exchange: check the remote relay's content and send ours if it differs. `nonce` must be random.
    pub fn begin(&mut self, outgoing: Outgoing, nonce: Nonce) {
        self.outgoing = outgoing;
        self.nonce = nonce;
        self.exchange = self.exchange.wrapping_add(1);
        self.sessions = 0;
        // Leave a session well before its counter runs out.
        if self.session.as_ref().is_some_and(|s| s.sent > u16::MAX / 2) {
            self.session = None;
        }
        if self.session.is_some() {
            self.enter(State::Check);
        } else {
            self.start_session();
        }
    }

    fn enter(&mut self, state: State) {
        self.state = state;
        self.waiting = false;
        self.tries = 0;
    }

    fn start_session(&mut self) {
        self.session = None;
        self.sessions += 1;
        if self.sessions > SESSIONS {
            return self.enter(State::Done(End::NoAnswer));
        }
        // A second session within one exchange needs a nonce of its own; the remote relay's is random as well.
        self.nonce[0] = self.nonce[0].wrapping_add(1);
        self.handshakes += 1;
        self.enter(State::Hello);
    }

    fn piece_size(&self) -> usize {
        self.piece.max(self.outgoing.record.len().div_ceil(MAX_PIECES))
    }

    fn seal(&mut self, plain: &[u8]) -> Step {
        match self.session.as_mut().and_then(|s| s.seal(plain)) {
            Some(packet) => Step::Send(packet),
            None => {
                self.session = None;
                self.enter(State::Done(End::NoAnswer));
                Step::Done(End::NoAnswer)
            }
        }
    }

    /// What to do next. `clock` is this relay's now, if it is set.
    pub fn step(&mut self, clock: Option<Clock>) -> Step {
        let answer_ms = |len: usize| airtime_us(len) / 1000 + ANSWER_MS;
        match self.state {
            State::Done(end) => Step::Done(end),
            State::Hello if self.waiting => Step::Listen(answer_ms(HANDSHAKE_LEN)),
            State::Hello => {
                self.waiting = true;
                Step::Send(self.pair.hello(&self.nonce))
            }
            State::Check if self.waiting => Step::Listen(answer_ms(HEADER + 6 + TAG)),
            State::Check => {
                self.waiting = true;
                let mut plain = [&[CHECK, self.exchange][..], &self.outgoing.digest].concat();
                if let Some(mut clock) = clock {
                    // The time when the packet will have arrived.
                    clock.utc_ms += airtime_us(HEADER + plain.len() + Clock::LEN + TAG) / 1000;
                    plain.extend(clock.bytes());
                }
                self.seal(&plain)
            }
            State::Piece(_) if self.waiting => Step::Listen(answer_ms(HEADER + 10 + TAG) + STORE_MS),
            State::Piece(at) => {
                let Some(&index) = self.missing.get(at) else {
                    self.enter(State::Done(End::NoAnswer));
                    return Step::Done(End::NoAnswer);
                };
                let last = at + 1 == self.missing.len();
                if last {
                    self.waiting = true;
                } else {
                    self.state = State::Piece(at + 1);
                }
                let count = self.outgoing.record.chunks(self.piece_size()).len() as u8;
                let mut plain = vec![PIECE, self.exchange, index | if last { ANSWER } else { 0 }, count];
                plain.extend(
                    self.outgoing
                        .record
                        .chunks(self.piece_size())
                        .nth(index.into())
                        .unwrap_or_default(),
                );
                self.seal(&plain)
            }
        }
    }

    /// Nobody answered in time.
    pub fn timeout(&mut self) {
        self.tries += 1;
        self.repeats += 1;
        self.waiting = false;
        match self.state {
            _ if self.tries < TRIES => {
                // Ask again with the last missing piece alone.
                if let State::Piece(_) = self.state {
                    self.state = State::Piece(self.missing.len().saturating_sub(1));
                }
            }
            State::Hello => self.enter(State::Done(End::NoAnswer)),
            State::Check | State::Piece(_) => self.start_session(),
            State::Done(_) => (),
        }
    }

    /// Take a packet. Returns whether it was the answer waited for.
    pub fn packet(&mut self, packet: &[u8]) -> bool {
        if self.state == State::Hello {
            let Some(nonce) = self.pair.nonce(WELCOME, packet) else {
                return false;
            };
            if !same(packet, &self.pair.welcome(&self.nonce, &nonce)) {
                return false;
            }
            self.session = Some(self.pair.session(&self.nonce, &nonce, Role::Bridge));
            self.enter(State::Check);
            return true;
        }
        let Some(plain) = self.session.as_mut().and_then(|s| s.open(packet)) else {
            return false;
        };
        match (self.state, plain.as_slice()) {
            (State::Check, &[STATUS, exchange, held, ref heard @ ..]) if exchange == self.exchange => {
                self.heard = signal(heard).or(self.heard);
                if held == 1 {
                    self.enter(State::Done(End::Same));
                } else {
                    let pieces = self.outgoing.record.chunks(self.piece_size()).len();
                    self.missing = (0..pieces as u8).collect();
                    self.enter(State::Piece(0));
                }
                true
            }
            (State::Piece(_), &[ACK, exchange, a, b, c, d, result, ref heard @ ..]) if exchange == self.exchange => {
                self.heard = signal(heard).or(self.heard);
                let have = u32::from_le_bytes([a, b, c, d]);
                match result {
                    0 => {
                        let before = self.missing.len();
                        self.missing.retain(|&index| have & (1 << index) == 0);
                        self.repeats += self.missing.len() as u32;
                        let tries = if self.missing.len() < before { 0 } else { self.tries + 1 };
                        self.enter(State::Piece(0));
                        self.tries = tries;
                        if tries >= TRIES {
                            self.enter(State::Done(End::NoAnswer));
                        }
                    }
                    1 => self.enter(State::Done(End::Stored)),
                    _ => self.enter(State::Done(End::Refused)),
                }
                true
            }
            _ => false,
        }
    }
}

/// What the remote relay's end makes of a packet.
#[derive(PartialEq, Debug)]
pub enum Heard {
    /// Not for this link, or nothing to do.
    Nothing,
    Answer(Vec<u8>),
    /// A complete content record: store it, then send the answer from [`Remote::stored`].
    Content(Vec<u8>),
}

struct Assembly {
    exchange: u8,
    pieces: Vec<Option<Vec<u8>>>,
    /// Whether the content was accepted, once it was complete.
    result: Option<bool>,
}

impl Assembly {
    fn answer(&self, heard: Signal) -> Vec<u8> {
        let have = self
            .pieces
            .iter()
            .enumerate()
            .filter(|(_, piece)| piece.is_some())
            .fold(0u32, |have, (index, _)| have | 1 << index);
        let result = match self.result {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        };
        let mut plain = vec![ACK, self.exchange];
        plain.extend(have.to_le_bytes());
        plain.push(result);
        plain.extend(signal_bytes(heard));
        plain
    }
}

/// The remote relay's end of the link.
pub struct Remote {
    pair: Pair,
    session: Option<Session>,
    /// Answered but not used yet: a replayed hello must not end the session in use.
    offered: Option<Session>,
    assembly: Option<Assembly>,
    /// The bridge's clock when the latest packet arrived, if that carried it.
    pub clock: Option<Clock>,
}

impl Remote {
    pub fn new(me: DeviceId, config: &LinkConfig) -> Option<Self> {
        Some(Self {
            pair: config.pair(me)?,
            session: None,
            offered: None,
            assembly: None,
            clock: None,
        })
    }

    fn answer(&mut self, plain: &[u8]) -> Heard {
        self.session
            .as_mut()
            .and_then(|s| s.seal(plain))
            .map_or(Heard::Nothing, Heard::Answer)
    }

    /// Take a packet that arrived with `heard`. `held` is the digest of this relay's content; `nonce` must be random.
    pub fn packet(&mut self, packet: &[u8], heard: Signal, held: Digest, nonce: Nonce) -> Heard {
        if let Some(bridge_nonce) = self.pair.nonce(HELLO, packet) {
            if !same(packet, &self.pair.hello(&bridge_nonce)) {
                return Heard::Nothing;
            }
            self.offered = Some(self.pair.session(&bridge_nonce, &nonce, Role::Remote));
            return Heard::Answer(self.pair.welcome(&bridge_nonce, &nonce));
        }
        let plain = if let Some(plain) = self.offered.as_mut().and_then(|s| s.open(packet)) {
            self.session = self.offered.take();
            self.assembly = None;
            plain
        } else if let Some(plain) = self.session.as_mut().and_then(|s| s.open(packet)) {
            plain
        } else {
            return Heard::Nothing;
        };
        match plain.as_slice() {
            [CHECK, exchange, rest @ ..] => {
                let (digest, clock) = rest.split_at(rest.len().min(held.len()));
                self.clock = Clock::parse(clock);
                let mut status = vec![STATUS, *exchange, u8::from(same(digest, &held))];
                status.extend(signal_bytes(heard));
                self.answer(&status)
            }
            [PIECE, exchange, index, count, bytes @ ..] => self.piece(*exchange, *index, *count, bytes, heard),
            _ => Heard::Nothing,
        }
    }

    fn piece(&mut self, exchange: u8, index: u8, count: u8, bytes: &[u8], heard: Signal) -> Heard {
        let (wanted, index, count) = (index & ANSWER != 0, usize::from(index & !ANSWER), usize::from(count));
        if count == 0 || count > MAX_PIECES || index >= count {
            return Heard::Nothing;
        }
        let assembly = match &mut self.assembly {
            Some(a) if a.exchange == exchange && a.pieces.len() == count => a,
            other => other.insert(Assembly {
                exchange,
                pieces: vec![None; count],
                result: None,
            }),
        };
        if assembly.result.is_none() {
            assembly.pieces[index] = Some(bytes.to_vec());
            if assembly.pieces.iter().all(Option::is_some) {
                return Heard::Content(assembly.pieces.iter().flatten().flatten().copied().collect());
            }
        }
        if !wanted {
            return Heard::Nothing;
        }
        let plain = assembly.answer(heard);
        self.answer(&plain)
    }

    /// The content just handed over was stored or refused: the packet that says so.
    pub fn stored(&mut self, accepted: bool, heard: Signal) -> Option<Vec<u8>> {
        let assembly = self.assembly.as_mut()?;
        assembly.result = Some(accepted);
        let plain = assembly.answer(heard);
        match self.answer(&plain) {
            Heard::Answer(packet) => Some(packet),
            _ => None,
        }
    }
}

/// When a bridge turns to one of its remote relays. They share the radio, one exchange at a time.
#[derive(Default, Debug)]
pub struct Schedule {
    /// The content revision the remote relay is known to hold.
    synced: Option<u64>,
    /// When to check again, and when the latest exchange began: uptime in milliseconds.
    due: u64,
    began: u64,
    pub failures: u32,
}

impl Schedule {
    /// A relay that did not answer lets the others go first unless they were served this much later.
    const YIELD_MS: u64 = 30_000;

    /// Whether an exchange is due with content at `revision`. The lowest rank goes first.
    pub fn rank(&self, revision: u64, now: u64) -> Option<u64> {
        let answers = self.failures == 0;
        let changed = answers && self.synced.is_some_and(|synced| synced != revision);
        (changed || now >= self.due).then(|| self.began + if answers { 0 } else { Self::YIELD_MS })
    }

    pub fn begin(&mut self, now: u64) {
        self.began = now;
    }

    /// Look again at this time.
    pub fn at(&mut self, due: u64) {
        self.due = due;
    }

    /// The exchange about `revision` is over. Check again after `interval_s`; without success already after 10 s, 20 s,
    /// 40 s and so on, up to that interval.
    pub fn finish(&mut self, end: End, revision: u64, now: u64, interval_s: u32) {
        let interval = u64::from(interval_s) * 1000;
        self.due = now
            + match end {
                End::Same | End::Stored => {
                    self.synced = Some(revision);
                    self.failures = 0;
                    interval
                }
                End::Refused | End::NoAnswer => {
                    self.failures += 1;
                    interval.min(10_000 << (self.failures - 1).min(10))
                }
            };
    }
}

impl<S: Store> Relay<S> {
    /// Whether the configuration asks for the LoRa radio. Off by default: most relays have no LoRa antenna, and sending
    /// without one can damage the radio.
    pub fn radio_enabled(&self) -> bool {
        self.store.radio_enabled()
    }

    /// The pairings with other relays. None if they cannot be read: an administrator pairs again.
    pub fn radio_links(&self) -> Vec<LinkConfig> {
        let links = self.store.radio_links().unwrap_or_default();
        let links: Vec<LinkConfig> = serde_json::from_slice(&links).unwrap_or_default();
        links.into_iter().filter_map(|link| link.checked().ok()).collect()
    }

    /// Pair with another relay, or change the pairing with it. A relay is a bridge to up to [`MAX_REMOTES`] others or the
    /// remote relay of a single one.
    pub fn add_radio_link(&mut self, link: LinkConfig) -> Result<()> {
        if link.peer == self.id.to_string() {
            return Err(Error::Settings);
        }
        if link.role == Role::Remote && self.managed() {
            return Err(Error::Managed);
        }
        let mut links = self.radio_links();
        links.retain(|l| l.peer != link.peer);
        let room = match link.role {
            Role::Bridge => links.len() < MAX_REMOTES && links.iter().all(|l| l.role == Role::Bridge),
            Role::Remote => links.is_empty(),
        };
        if !room {
            return Err(Error::Paired);
        }
        links.push(link);
        self.store_radio_links(&links)
    }

    /// End the pairing with `peer`.
    pub fn remove_radio_link(&mut self, peer: DeviceId) -> Result<()> {
        let mut links = self.radio_links();
        let before = links.len();
        links.retain(|l| l.peer != peer.to_string());
        if links.len() == before {
            return Err(Error::NotFound);
        }
        self.store_radio_links(&links)
    }

    fn store_radio_links(&mut self, links: &[LinkConfig]) -> Result<()> {
        let bytes = (!links.is_empty()).then(|| serde_json::to_vec(links)).transpose()?;
        self.store.set_radio_links(bytes.as_deref())
    }

    /// What the content says, without its revision and time, which each relay counts for itself.
    pub fn radio_digest(&self) -> Digest {
        let content = Content {
            target: Target::Relay(DeviceId([0; 6])),
            revision: 1,
            issued_at: None,
            operation: self.state.directive.clone(),
        };
        let hash = wire::encode(&Message::Content(content)).map(Sha256::digest);
        hash.map_or([0; 8], |hash| {
            let mut digest = [0; 8];
            digest.copy_from_slice(&hash[..8]);
            digest
        })
    }

    /// Local time's offset from UTC in minutes at `utc_ms`: by this relay's time zone, or the bridge's without one.
    pub fn offset_min(&self, utc_ms: u64) -> i16 {
        crate::timezone::Zone::parse(&self.state.settings.time_zone).map_or(self.bridge_offset_min, |zone| {
            zone.offset_min(i64::try_from(utc_ms / 1000).unwrap_or(0))
        })
    }

    /// Changes whenever [`Self::radio_content`] may have.
    pub fn radio_revision(&self) -> u64 {
        self.state.revision
    }

    /// This relay's content for the remote one; none before anything was set here.
    pub fn radio_content(&self, remote: DeviceId) -> Option<Outgoing> {
        if self.state.revision == 0 {
            return None;
        }
        let content = Content {
            target: Target::Relay(remote),
            ..self.content(&self.state)
        };
        Some(Outgoing {
            record: pack(&wire::encode(&Message::Content(content)).ok()?),
            digest: self.radio_digest(),
        })
    }

    /// Store content that came over the radio. A relay that Politburo manages takes it only from there.
    pub fn accept_radio_content(&mut self, packed: &[u8], uptime: u64) -> Result<()> {
        if self.managed() {
            return Err(Error::Managed);
        }
        let record = unpack(packed)?;
        let content = wire::decode_content(&record, Target::Relay(self.id))?;
        let issued_at = content.issued_at;
        self.submit(content.operation.into_owned(), None, uptime, issued_at)?;
        self.event(uptime, "Content received over LoRa");
        Ok(())
    }
}

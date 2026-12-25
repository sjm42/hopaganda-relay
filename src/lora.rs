// SPDX-License-Identifier: MIT
//! The LoRa link between a bridge relay and its remote ones, an experiment. Everything here is portable and does no
//! input or output of its own: the radio task sends and receives for it.
//!
//! The bridge shares a 256-bit key with each remote relay and has a session of its own with each. It starts a session
//! with an authenticated handshake in which both contribute a random nonce, so the session keys are new each time and
//! nothing recorded earlier is accepted. Nothing needs to be stored: a relay that restarted no longer answers, and the
//! bridge starts a new session.
//!
//! In a session the bridge asks the questions. A check names the records the remote relay should hold, by digest.
//! Those it lacks follow, each compressed and in up to 32 pieces, and the remote relay answers the last one with the
//! pieces it has. Then the bridge fetches what the remote relay has to report, in the same way. A remote relay with
//! urgent news may say so at any time, which makes the bridge check at once. One that just started has no session to
//! say anything in. It knocks, so that the bridge starts one without waiting for its next check.
//!
//! Each end tells the other how it is heard: the remote relay in its answers, the bridge at the end of a check. The
//! bridge last heard the remote relay some time ago, unless that asked for the check, so it adds the age. Remote relays
//! up to 2.2.0 ignore what follows the records.
//!
//! A bridge is always updated before its remote relays, so a bridge has to understand every version of the link since
//! [`VERSION`] 2, and a remote relay only its own. The hello therefore keeps its form for good, and the welcome says
//! which version the remote relay speaks.
//!
//! ```text
//! hello    a1 bridge(6) remote(6) nonce(8) version tag(8)
//! welcome  a2 bridge(6) remote(6) nonce(8) version tag(8)
//! data     a3 session(2) counter(2) encrypted tag(8)
//! knock    a4 bridge(6) remote(6) nonce(8) version tag(8)
//!
//! check    01 exchange taken clock(8) (stream digest(8))* (signal(3) minutes)
//! status   81 exchange held news vitals(10) signal(3)
//! piece    02 transfer index count bytes
//! ack      82 transfer have(4) result news signal(3)
//! pull     03 transfer have(4)
//! report   83 transfer index count bytes
//! news     84
//! ```
use crate::{
    Error, Relay, Result, Store,
    radio::{MAX_PACKET, POWER_DBM, Signal, airtime_us},
};
use aes::Aes128;
use ccm::{
    Ccm, KeyInit,
    aead::{Aead, Payload},
    consts::{U8, U13},
};
use hmac::{Hmac, Mac};
use hopaganda_proto::{
    DeviceId,
    managed::{MAX_BODY_BYTES, PairingMark},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::fmt;

type Cipher = Ccm<Aes128, U8, U13>;
pub type Nonce = [u8; 8];
pub type Digest = [u8; 8];

const HELLO: u8 = 0xa1;
const WELCOME: u8 = 0xa2;
const DATA: u8 = 0xa3;
const KNOCK: u8 = 0xa4;
/// The version of the link this firmware speaks. 2.0.0 brought the first one that bridges keep supporting.
pub const VERSION: u8 = 2;
const TAG: usize = 8;
const HANDSHAKE_LEN: usize = 1 + 6 + 6 + 8 + 1 + TAG;
const HEADER: usize = 5;
/// Kind, transfer, index and count, before the bytes of a piece.
const PIECE_HEADER: usize = 4;
pub const MAX_PIECE: usize = MAX_PACKET - HEADER - TAG - PIECE_HEADER;
const MAX_PIECES: usize = 32;
const PLAIN: u8 = 0;
const DEFLATED: u8 = 1;

const CHECK: u8 = 0x01;
const PIECE: u8 = 0x02;
const PULL: u8 = 0x03;
const STATUS: u8 = 0x81;
const ACK: u8 = 0x82;
const REPORT: u8 = 0x83;
const NEWS: u8 = 0x84;
/// In a piece's index: the last one of this round, so that the other end answers.
const LAST: u8 = 0x80;

/// Remote relays of one bridge.
pub const MAX_REMOTES: usize = hopaganda_proto::managed::MAX_REMOTES;

/// Tries of one packet before the bridge concludes that the session is gone.
const TRIES: u8 = 5;
/// Sessions tried within one exchange.
const SESSIONS: u8 = 2;
/// What an answer may take beside its airtime.
const ANSWER_MS: u64 = 400;
/// More for the remote relay to store content.
const STORE_MS: u64 = 2500;
/// More for the remote relay to collect and compress its reports.
const COLLECT_MS: u64 = 600;

#[derive(Serialize, Deserialize, Copy, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Sends its content to the other relay.
    Bridge,
    /// Takes its content from the other relay.
    Remote,
}

/// The pairing with one other relay. A relay has several as a bridge, or a single one as a remote relay. They are
/// stored apart from the settings record so that older firmware still reads that.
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
    pub fn new(role: Role, peer: DeviceId, key: &[u8; 32]) -> Self {
        LinkConfig {
            role,
            peer: peer.to_string(),
            key: crate::backup::hex(key),
            power_dbm: full_power(),
            interval_s: default_interval(),
            piece: default_piece(),
            drop_percent: 0,
        }
    }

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

    /// Tells this pairing from an earlier one with the same relay, without revealing the key.
    pub fn mark(&self, me: DeviceId) -> Option<PairingMark> {
        let mac = self.pair(me)?.mac(b"mark", &[]);
        mac.first_chunk().copied().map(PairingMark)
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
        mac.update(b"hopaganda lora 2 ");
        mac.update(label);
        mac.update(&self.bridge.0);
        mac.update(&self.remote.0);
        for part in parts {
            mac.update(part);
        }
        mac.finalize().into_bytes().into()
    }

    /// The packet up to its tag, and the tag.
    fn handshake(&self, kind: u8, nonce: &Nonce, version: u8, tag: &[u8; 32]) -> Vec<u8> {
        [
            &[kind][..],
            &self.bridge.0,
            &self.remote.0,
            nonce,
            &[version],
            &tag[..TAG],
        ]
        .concat()
    }

    fn hello(&self, bridge_nonce: &Nonce, version: u8) -> Vec<u8> {
        let tag = self.mac(b"hello", &[bridge_nonce, &[version]]);
        self.handshake(HELLO, bridge_nonce, version, &tag)
    }

    fn welcome(&self, bridge_nonce: &Nonce, remote_nonce: &Nonce, version: u8) -> Vec<u8> {
        let tag = self.mac(b"welcome", &[bridge_nonce, remote_nonce, &[version]]);
        self.handshake(WELCOME, remote_nonce, version, &tag)
    }

    fn knock(&self, nonce: &Nonce, version: u8) -> Vec<u8> {
        self.handshake(KNOCK, nonce, version, &self.mac(b"knock", &[nonce, &[version]]))
    }

    /// The nonce and version in a handshake packet for this pair, not yet authenticated.
    fn opening(&self, kind: u8, packet: &[u8]) -> Option<(Nonce, u8)> {
        let addressed = packet.len() == HANDSHAKE_LEN
            && packet[0] == kind
            && packet[1..7] == self.bridge.0
            && packet[7..13] == self.remote.0;
        let nonce = addressed.then(|| packet[13..21].try_into().ok()).flatten()?;
        Some((nonce, packet[21]))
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

/// Whether a packet belongs to a link, this relay's or another's.
pub fn is_link_packet(packet: &[u8]) -> bool {
    matches!(packet.first(), Some(&(HELLO | WELCOME | DATA | KNOCK)))
}

/// Compare without revealing by the time taken how much matched.
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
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

/// The record as sent: `head`, then the bytes, compressed if that makes them shorter. The byte between says which.
fn pack(head: u8, record: &[u8]) -> Vec<u8> {
    let deflated = miniz_oxide::deflate::compress_to_vec(record, 9);
    let (kind, bytes) = if deflated.len() < record.len() {
        (DEFLATED, deflated.as_slice())
    } else {
        (PLAIN, record)
    };
    [&[head, kind], bytes].concat()
}

/// The head and the record of a packed one.
pub fn unpack(packed: &[u8]) -> Result<(u8, Vec<u8>)> {
    let record = match packed {
        [_, PLAIN, record @ ..] if record.len() <= MAX_BODY_BYTES => record.to_vec(),
        [_, DEFLATED, bytes @ ..] => {
            miniz_oxide::inflate::decompress_to_vec_with_limit(bytes, MAX_BODY_BYTES).map_err(|_| Error::Malformed)?
        }
        _ => return Err(Error::Malformed),
    };
    Ok((packed[0], record))
}

fn piece_size(piece: usize, packed: &[u8]) -> usize {
    piece.max(packed.len().div_ceil(MAX_PIECES))
}

/// A record too large for the most pieces of the largest size.
fn oversized(packed: &[u8]) -> bool {
    packed.len() > MAX_PIECES * MAX_PIECE
}

/// The pieces of a record received so far.
struct Pieces {
    transfer: u8,
    pieces: Vec<Option<Vec<u8>>>,
}

impl Pieces {
    /// Add a piece to `slot`, which starts over with another transfer. Returns none if the piece makes no sense, else
    /// whether it was new.
    fn add(slot: &mut Option<Self>, transfer: u8, index: usize, count: usize, bytes: &[u8]) -> Option<bool> {
        if count == 0 || count > MAX_PIECES || index >= count {
            return None;
        }
        if !slot
            .as_ref()
            .is_some_and(|p| p.transfer == transfer && p.pieces.len() == count)
        {
            *slot = Some(Pieces {
                transfer,
                pieces: vec![None; count],
            });
        }
        let piece = slot.as_mut()?.pieces.get_mut(index)?;
        let new = piece.is_none();
        if new {
            *piece = Some(bytes.to_vec());
        }
        Some(new)
    }

    fn have(&self) -> u32 {
        self.pieces
            .iter()
            .enumerate()
            .filter(|(_, piece)| piece.is_some())
            .fold(0, |have, (index, _)| have | 1 << index)
    }

    /// The whole record once every piece is there.
    fn whole(&self) -> Option<Vec<u8>> {
        let whole = self.pieces.iter().all(Option::is_some);
        whole.then(|| self.pieces.iter().flatten().flatten().copied().collect())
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

/// A signal and how many minutes ago it was measured, 255 at most.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Aged {
    pub signal: Signal,
    pub minutes: u8,
}

impl Aged {
    const LEN: usize = 4;

    fn bytes(self) -> [u8; Self::LEN] {
        let [low, high, snr] = signal_bytes(self.signal);
        [low, high, snr, self.minutes]
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let (heard, &[minutes, ..]) = bytes.split_at_checked(3)? else {
            return None;
        };
        signal(heard).map(|signal| Self { signal, minutes })
    }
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
        let utc_ms = u64::from_le_bytes([a, b, c, d, e, f, 0, 0]);
        (utc_ms > 0).then_some(Clock {
            utc_ms,
            offset_min: i16::from_le_bytes([low, high]),
        })
    }
}

/// The kinds of record a bridge has for a remote relay.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum Stream {
    /// The bridge's own content, for a relay nobody manages.
    Mirror = 1,
    /// Politburo's records for the remote relay, byte for byte: `relay/R/config`, `displays` and `set`.
    Config = 2,
    Displays = 3,
    Content = 4,
    /// Displays whose pairing Politburo rejected: their IDs.
    Rejected = 5,
    /// `relay/R/command`.
    Command = 6,
    /// Politburo no longer manages the remote relay.
    Removed = 7,
    /// Where the bridge reaches Politburo's device listener, for downloads: the certificate's SHA-256, then the URL.
    Politburo = 8,
    /// What became of the remote relay's backup: 1 if Politburo has it or 0 if it refused it, then the SHA-256.
    Backup = 9,
    /// Rejected BLE associations, each display ID followed by its pairing mark.
    RejectedBond = 10,
}

impl Stream {
    pub fn parse(byte: u8) -> Option<Self> {
        use Stream::*;
        [
            Mirror,
            Config,
            Displays,
            Content,
            Rejected,
            Command,
            Removed,
            Politburo,
            Backup,
            RejectedBond,
        ]
        .into_iter()
        .find(|stream| *stream as u8 == byte)
    }
}

/// A record the remote relay should hold.
#[derive(Clone, PartialEq, Debug)]
pub struct Outgoing {
    pub stream: Stream,
    pub record: Vec<u8>,
    pub digest: Digest,
}

impl Outgoing {
    /// A record known by the digest of its exact bytes.
    pub fn new(stream: Stream, record: Vec<u8>) -> Self {
        let digest = digest(&record);
        Self { stream, record, digest }
    }
}

/// The first eight bytes of the SHA-256.
pub fn digest(bytes: &[u8]) -> Digest {
    let mut digest = [0; 8];
    digest.copy_from_slice(&Sha256::digest(bytes)[..8]);
    digest
}

/// How the remote relay does. It travels with every answer to a check; memory in KiB.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Vitals {
    pub uptime_s: u32,
    pub heap_free: u16,
    pub heap_min: u16,
    pub psram_free: u16,
}

impl Vitals {
    const LEN: usize = 10;

    fn bytes(self) -> Vec<u8> {
        let mut bytes = self.uptime_s.to_le_bytes().to_vec();
        for value in [self.heap_free, self.heap_min, self.psram_free] {
            bytes.extend(value.to_le_bytes());
        }
        bytes
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        let &[a, b, c, d, e, f, g, h, i, j] = bytes else {
            return None;
        };
        Some(Vitals {
            uptime_s: u32::from_le_bytes([a, b, c, d]),
            heap_free: u16::from_le_bytes([e, f]),
            heap_min: u16::from_le_bytes([g, h]),
            psram_free: u16::from_le_bytes([i, j]),
        })
    }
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
    /// The remote relay already held every record.
    Same,
    /// It has stored what it lacked.
    Stored,
    /// It got a record and refused it.
    Refused,
    NoAnswer,
}

#[derive(PartialEq, Copy, Clone)]
enum State {
    Hello,
    Check,
    /// Sending the piece at this position of `missing`.
    Piece(usize),
    /// Fetching the remote relay's reports.
    Pull,
    Done(End),
}

/// The bridge's end of the link.
pub struct Bridge {
    pair: Pair,
    piece: usize,
    session: Option<Session>,
    nonce: Nonce,
    records: Vec<Outgoing>,
    /// Records the remote relay lacks, the next one last.
    queue: Vec<usize>,
    /// The one being sent, packed.
    packed: Vec<u8>,
    /// What the remote relay has stored or refused in this session. It may see a record as outdated and then never
    /// hold it, so none is sent twice.
    settled: Vec<(Stream, Digest)>,
    /// Counts checks and transfers.
    number: u8,
    state: State,
    /// The packet for the state has been sent: listen for its answer.
    waiting: bool,
    tries: u8,
    sessions: u8,
    /// Pieces the remote relay does not have yet.
    missing: Vec<u8>,
    end: End,
    /// The remote relay has something to report.
    news: bool,
    reports: Option<Pieces>,
    progress: bool,
    /// The number of the latest reports fetched whole, 0 for none.
    taken: u8,
    /// Those reports, for the relay to use, and whether more are waiting.
    pub bundle: Option<(Vec<u8>, bool)>,
    /// The remote relay asked to be checked soon.
    pub urgent: bool,
    /// The nonce of its latest knock: the same packet again is a replay.
    knocked: Option<Nonce>,
    /// The version of the link the remote relay speaks, from its latest welcome.
    pub version: Option<u8>,
    /// Packets sent again and sessions started since the start.
    pub repeats: u32,
    pub handshakes: u32,
    /// How the remote relay last heard this one, and how it does.
    pub heard: Option<Signal>,
    /// How this relay last heard the remote one, to tell it with the next check.
    pub hears: Option<Aged>,
    pub vitals: Option<Vitals>,
}

impl Bridge {
    pub fn new(me: DeviceId, config: &LinkConfig) -> Option<Self> {
        Some(Self {
            pair: config.pair(me)?,
            piece: config.piece.into(),
            session: None,
            nonce: [0; 8],
            records: Vec::new(),
            queue: Vec::new(),
            packed: Vec::new(),
            settled: Vec::new(),
            number: 0,
            state: State::Done(End::NoAnswer),
            waiting: false,
            tries: 0,
            sessions: 0,
            missing: Vec::new(),
            end: End::Same,
            news: false,
            reports: None,
            progress: false,
            taken: 0,
            bundle: None,
            urgent: false,
            knocked: None,
            version: None,
            repeats: 0,
            handshakes: 0,
            heard: None,
            hears: None,
            vitals: None,
        })
    }

    pub fn remote(&self) -> DeviceId {
        self.pair.remote
    }

    /// Start an exchange: check that the remote relay holds `records`, eight at most, send those it lacks and fetch its
    /// reports. `nonce` must be random.
    pub fn begin(&mut self, records: Vec<Outgoing>, nonce: Nonce) {
        self.records = records;
        self.nonce = nonce;
        self.sessions = 0;
        self.urgent = false;
        self.bundle = None;
        // Leave a session well before its counter runs out.
        if self.session.as_ref().is_some_and(|s| s.sent > u16::MAX / 2) {
            self.session = None;
        }
        if self.session.is_some() {
            self.check();
        } else {
            self.start_session();
        }
    }

    fn enter(&mut self, state: State) {
        self.state = state;
        self.waiting = false;
        self.tries = 0;
    }

    fn done(&mut self, end: End) -> Step {
        self.enter(State::Done(end));
        Step::Done(end)
    }

    fn next_number(&mut self) {
        // 0 stands for none.
        self.number = self.number.checked_add(1).unwrap_or(1);
    }

    fn check(&mut self) {
        self.next_number();
        self.end = End::Same;
        self.news = false;
        self.enter(State::Check);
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

    /// Turn to the next record the remote relay lacks, then to its reports.
    fn next_record(&mut self) {
        while let Some(at) = self.queue.pop() {
            let Some(record) = self.records.get(at) else { continue };
            let packed = pack(record.stream as u8, &record.record);
            if oversized(&packed) {
                self.settled.push((record.stream, record.digest));
                self.end = End::Refused;
                continue;
            }
            let pieces = packed.chunks(piece_size(self.piece, &packed)).len();
            self.missing = (0..pieces as u8).collect();
            self.packed = packed;
            // Stays in the queue until it is settled.
            self.queue.push(at);
            self.next_number();
            return self.enter(State::Piece(0));
        }
        self.packed = Vec::new();
        if self.news {
            self.reports = None;
            self.progress = false;
            self.enter(State::Pull);
        } else {
            self.enter(State::Done(self.end));
        }
    }

    /// The remote relay stored or refused the record at the end of the queue.
    fn settle(&mut self, stored: bool) {
        if let Some(record) = self.queue.pop().and_then(|at| self.records.get(at)) {
            // The mirrored content can be changed locally on the remote relay, and then has to be sent again.
            if !stored || record.stream != Stream::Mirror {
                self.settled.push((record.stream, record.digest));
            }
        }
        if !stored {
            self.end = End::Refused;
        } else if self.end == End::Same {
            self.end = End::Stored;
        }
        self.next_record();
    }

    fn seal(&mut self, plain: &[u8]) -> Step {
        match self.session.as_mut().and_then(|s| s.seal(plain)) {
            Some(packet) => Step::Send(packet),
            None => {
                self.session = None;
                self.done(End::NoAnswer)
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
                Step::Send(self.pair.hello(&self.nonce, VERSION))
            }
            State::Check if self.waiting => Step::Listen(answer_ms(HEADER + 7 + Vitals::LEN + TAG)),
            State::Check => {
                self.waiting = true;
                let records = self.records.iter().take(8);
                let records = records.flat_map(|r| [&[r.stream as u8][..], &r.digest].concat());
                let records: Vec<u8> = records.collect();
                let hears = self.hears.map(Aged::bytes);
                let hears = hears.as_ref().map_or(&[][..], |bytes| bytes);
                let clock = clock.map_or([0; Clock::LEN], |mut clock| {
                    // The time when the packet will have arrived.
                    let len = HEADER + 3 + Clock::LEN + records.len() + hears.len() + TAG;
                    clock.utc_ms += airtime_us(len) / 1000;
                    clock.bytes()
                });
                self.seal(&[&[CHECK, self.number, self.taken][..], &clock, &records, hears].concat())
            }
            State::Piece(_) if self.waiting => Step::Listen(answer_ms(HEADER + 11 + TAG) + STORE_MS),
            State::Piece(at) => {
                let Some(&index) = self.missing.get(at) else {
                    return self.done(End::NoAnswer);
                };
                let last = at + 1 == self.missing.len();
                if last {
                    self.waiting = true;
                } else {
                    self.state = State::Piece(at + 1);
                }
                let plain = piece_packet(PIECE, self.number, (index, last), self.piece, &self.packed);
                self.seal(&plain)
            }
            // Wait for one piece at a time.
            State::Pull if self.waiting => Step::Listen(answer_ms(MAX_PACKET) + COLLECT_MS),
            State::Pull => {
                self.waiting = true;
                self.progress = false;
                let (transfer, have) = self.reports.as_ref().map_or((0, 0), |r| (r.transfer, r.have()));
                self.seal(&[&[PULL, transfer][..], &have.to_le_bytes()].concat())
            }
        }
    }

    /// Nobody answered in time.
    pub fn timeout(&mut self) {
        self.tries += 1;
        self.repeats += 1;
        self.waiting = false;
        match self.state {
            State::Pull => self.pull_again(),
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

    /// A round of reports ended with pieces missing.
    fn pull_again(&mut self) {
        self.waiting = false;
        if self.progress {
            self.tries = 0;
        }
        if self.tries >= TRIES {
            // The records did arrive. The reports wait for the next check.
            self.enter(State::Done(self.end));
        }
    }

    /// Take a packet that arrived outside an exchange with this remote relay. Returns whether it asks to be checked
    /// soon.
    pub fn unasked(&mut self, packet: &[u8]) -> bool {
        if let Some((nonce, version)) = self.pair.opening(KNOCK, packet) {
            if self.knocked == Some(nonce) || !same(packet, &self.pair.knock(&nonce, version)) {
                return false;
            }
            self.knocked = Some(nonce);
            // It has just started and knows nothing of an earlier session.
            self.session = None;
            return true;
        }
        self.packet(packet);
        std::mem::take(&mut self.urgent)
    }

    /// Take a packet. Returns whether it was the answer waited for.
    pub fn packet(&mut self, packet: &[u8]) -> bool {
        if self.state == State::Hello {
            let Some((nonce, version)) = self.pair.opening(WELCOME, packet) else {
                return false;
            };
            if !same(packet, &self.pair.welcome(&self.nonce, &nonce, version)) {
                return false;
            }
            self.version = Some(version);
            self.session = Some(self.pair.session(&self.nonce, &nonce, Role::Bridge));
            self.settled.clear();
            self.taken = 0;
            self.check();
            return true;
        }
        let Some(plain) = self.session.as_mut().and_then(|s| s.open(packet)) else {
            return false;
        };
        match (self.state, plain.as_slice()) {
            (_, [NEWS, ..]) => {
                self.urgent = true;
                false
            }
            (State::Check, &[STATUS, number, held, news, ref rest @ ..]) if number == self.number => {
                let (vitals, heard) = rest.split_at(rest.len().min(Vitals::LEN));
                self.vitals = Vitals::parse(vitals).or(self.vitals);
                self.heard = heard.get(..3).and_then(signal).or(self.heard);
                self.news = news != 0;
                let lacking = self.records.iter().take(8).enumerate();
                let lacking = lacking
                    .filter(|(at, record)| {
                        held & (1 << at) == 0 && !self.settled.contains(&(record.stream, record.digest))
                    })
                    .map(|(at, _)| at);
                self.queue = lacking.rev().collect();
                self.next_record();
                true
            }
            (State::Piece(_), &[ACK, number, a, b, c, d, result, news, ref heard @ ..]) if number == self.number => {
                self.heard = heard.get(..3).and_then(signal).or(self.heard);
                self.news = news != 0;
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
                    result => self.settle(result == 1),
                }
                true
            }
            (State::Pull, &[REPORT, transfer, index, count, ref bytes @ ..]) => {
                let (last, index) = (index & LAST != 0, usize::from(index & !LAST));
                let Some(new) = Pieces::add(&mut self.reports, transfer, index, count.into(), bytes) else {
                    return false;
                };
                self.progress |= new;
                if let Some(packed) = self.reports.as_ref().and_then(Pieces::whole) {
                    self.taken = transfer;
                    self.reports = None;
                    // What cannot be read now cannot be read later either.
                    self.bundle = unpack(&packed).ok().map(|(more, bundle)| (bundle, more != 0));
                    self.enter(State::Done(self.end));
                } else if last {
                    self.tries += 1;
                    self.repeats += 1;
                    self.pull_again();
                }
                true
            }
            _ => false,
        }
    }
}

/// The packet for the piece at `index` of `packed`, before sealing.
fn piece_packet(kind: u8, transfer: u8, (index, last): (u8, bool), piece: usize, packed: &[u8]) -> Vec<u8> {
    let mut pieces = packed.chunks(piece_size(piece, packed));
    let mut plain = vec![kind, transfer, index | if last { LAST } else { 0 }, pieces.len() as u8];
    plain.extend(pieces.nth(index.into()).unwrap_or_default());
    plain
}

/// The bridge's question whether this relay holds what it should.
#[derive(PartialEq, Debug, Clone)]
pub struct Check {
    /// The first one of a session: the bridge remembers no reports.
    pub fresh: bool,
    /// It has the reports offered last.
    pub taken: bool,
    /// The bridge's clock when the packet arrived.
    pub clock: Option<Clock>,
    pub records: Vec<(Option<Stream>, Digest)>,
    /// How the bridge last heard this relay, if it says.
    pub hears: Option<Aged>,
}

/// What the remote relay's end makes of a packet.
#[derive(PartialEq, Debug)]
pub enum Heard {
    /// Not for this link, or nothing to do.
    Nothing,
    Answer(Vec<Vec<u8>>),
    /// Send the answer from [`Remote::status`].
    Check(Check),
    /// A complete record, still packed: store it, then send the answer from [`Remote::stored`].
    Record(Vec<u8>),
    /// Send the packets from [`Remote::offer`].
    Pull,
}

/// The remote relay's end of the link.
pub struct Remote {
    pair: Pair,
    piece: usize,
    session: Option<Session>,
    /// Answered but not used yet: a replayed hello must not end the session in use.
    offered: Option<Session>,
    assembly: Option<Pieces>,
    /// Whether the record was accepted, once it was complete, and the news flag that went with that.
    result: Option<(bool, bool)>,
    /// The number of the latest check, to answer.
    check: u8,
    /// Reports on their way to the bridge: their number and the packed bundle.
    reports: Option<(u8, Vec<u8>)>,
    number: u8,
}

impl Remote {
    pub fn new(me: DeviceId, config: &LinkConfig) -> Option<Self> {
        Some(Self {
            pair: config.pair(me)?,
            piece: config.piece.into(),
            session: None,
            offered: None,
            assembly: None,
            result: None,
            check: 0,
            reports: None,
            number: 0,
        })
    }

    fn seal(&mut self, plain: &[u8]) -> Option<Vec<u8>> {
        self.session.as_mut()?.seal(plain)
    }

    /// Take a packet that arrived with `heard`. `nonce` must be random.
    pub fn packet(&mut self, packet: &[u8], heard: Signal, nonce: Nonce) -> Heard {
        if let Some((bridge_nonce, version)) = self.pair.opening(HELLO, packet) {
            if !same(packet, &self.pair.hello(&bridge_nonce, version)) {
                return Heard::Nothing;
            }
            self.offered = Some(self.pair.session(&bridge_nonce, &nonce, Role::Remote));
            return Heard::Answer(vec![self.pair.welcome(&bridge_nonce, &nonce, VERSION)]);
        }
        let mut fresh = false;
        let plain = if let Some(plain) = self.offered.as_mut().and_then(|s| s.open(packet)) {
            self.session = self.offered.take();
            self.assembly = None;
            self.reports = None;
            fresh = true;
            plain
        } else if let Some(plain) = self.session.as_mut().and_then(|s| s.open(packet)) {
            plain
        } else {
            return Heard::Nothing;
        };
        match plain.as_slice() {
            [CHECK, number, taken, rest @ ..] if rest.len() >= Clock::LEN => {
                let (clock, records) = rest.split_at(Clock::LEN);
                let (records, hears) = records.as_chunks::<9>();
                self.check = *number;
                // Transfer numbers come round again.
                (self.assembly, self.result) = (None, None);
                let taken = self.reports.take_if(|(number, _)| number == taken).is_some();
                Heard::Check(Check {
                    fresh,
                    taken,
                    clock: Clock::parse(clock),
                    hears: Aged::parse(hears),
                    records: records
                        .iter()
                        .map(|&[stream, a, b, c, d, e, f, g, h]| (Stream::parse(stream), [a, b, c, d, e, f, g, h]))
                        .take(8)
                        .collect(),
                })
            }
            [PIECE, transfer, index, count, bytes @ ..] => self.piece(*transfer, *index, *count, bytes, heard),
            &[PULL, transfer, a, b, c, d, ..] => match &self.reports {
                Some((number, _)) if *number == transfer => {
                    Heard::Answer(self.report_packets(u32::from_le_bytes([a, b, c, d])))
                }
                _ => Heard::Pull,
            },
            _ => Heard::Nothing,
        }
    }

    /// The answer to the latest check: which of its records this relay holds, bit by bit, and whether it has reports.
    pub fn status(&mut self, held: u8, news: bool, vitals: Vitals, heard: Signal) -> Option<Vec<u8>> {
        let mut plain = vec![STATUS, self.check, held, u8::from(news)];
        plain.extend(vitals.bytes());
        plain.extend(signal_bytes(heard));
        self.seal(&plain)
    }

    fn piece(&mut self, transfer: u8, index: u8, count: u8, bytes: &[u8], heard: Signal) -> Heard {
        let (last, index) = (index & LAST != 0, usize::from(index & !LAST));
        let known = self.assembly.as_ref().is_some_and(|a| a.transfer == transfer);
        if !known {
            self.result = None;
        }
        // A piece of a record already dealt with only asks for the result again.
        if self.result.is_none() {
            if Pieces::add(&mut self.assembly, transfer, index, count.into(), bytes).is_none() {
                return Heard::Nothing;
            }
            if let Some(record) = self.assembly.as_ref().and_then(Pieces::whole) {
                return Heard::Record(record);
            }
        }
        if !last {
            return Heard::Nothing;
        }
        self.ack(heard)
            .map_or(Heard::Nothing, |packet| Heard::Answer(vec![packet]))
    }

    fn ack(&mut self, heard: Signal) -> Option<Vec<u8>> {
        let assembly = self.assembly.as_ref()?;
        let mut plain = vec![ACK, assembly.transfer];
        plain.extend(assembly.have().to_le_bytes());
        plain.extend(match self.result {
            None => [0, 0],
            Some((accepted, news)) => [if accepted { 1 } else { 2 }, u8::from(news)],
        });
        plain.extend(signal_bytes(heard));
        self.seal(&plain)
    }

    /// The record just handed over was stored or refused, and this relay has reports or not: the packet that says so.
    pub fn stored(&mut self, accepted: bool, news: bool, heard: Signal) -> Option<Vec<u8>> {
        self.result = Some((accepted, news));
        self.ack(heard)
    }

    /// The packets with reports for the bridge. `more` says that others are waiting.
    pub fn offer(&mut self, bundle: &[u8], more: bool) -> Vec<Vec<u8>> {
        let packed = pack(u8::from(more), bundle);
        if oversized(&packed) {
            return Vec::new();
        }
        self.number = self.number.checked_add(1).unwrap_or(1);
        self.reports = Some((self.number, packed));
        self.report_packets(0)
    }

    /// The pieces the bridge does not have.
    fn report_packets(&mut self, have: u32) -> Vec<Vec<u8>> {
        let Some((number, packed)) = &self.reports else {
            return Vec::new();
        };
        let count = packed.chunks(piece_size(self.piece, packed)).len() as u8;
        let missing: Vec<u8> = (0..count).filter(|index| have & (1 << index) == 0).collect();
        let last = missing.last().copied();
        let plain: Vec<_> = missing
            .iter()
            .map(|&index| piece_packet(REPORT, *number, (index, Some(index) == last), self.piece, packed))
            .collect();
        plain.iter().filter_map(|plain| self.seal(plain)).collect()
    }

    /// The packet that asks the bridge to check soon; none before the first session.
    pub fn news(&mut self) -> Option<Vec<u8>> {
        self.seal(&[NEWS])
    }

    /// The packet that asks the bridge to start a session; none once there is one. `nonce` must be random.
    pub fn knock(&self, nonce: Nonce) -> Option<Vec<u8>> {
        self.session.is_none().then(|| self.pair.knock(&nonce, VERSION))
    }

    /// The packet that asks the bridge to check now, for somebody who waits for it. The bridge may have lost the
    /// session, so the `last` try starts a new one. That makes this relay report everything again.
    pub fn call(&mut self, last: bool, nonce: Nonce) -> Vec<u8> {
        let news = if last { None } else { self.news() };
        news.unwrap_or_else(|| self.pair.knock(&nonce, VERSION))
    }
}

/// Somebody at the remote relay wants to hear from the bridge now: ask it a few times.
#[derive(Default, Debug)]
pub struct Asking {
    /// Packets sent, and when to go on: uptime in milliseconds.
    tries: u8,
    at: Option<u64>,
}

/// What to do about it.
#[derive(PartialEq, Debug)]
pub enum AskStep {
    Nothing,
    /// Send the packet from [`Remote::call`]; whether it is the last one.
    Send(bool),
    /// The bridge did not answer.
    GiveUp,
}

impl Asking {
    const TRIES: u8 = 3;
    /// Long enough for the bridge to start a session and check.
    const WAIT_MS: u64 = 4000;

    pub fn active(&self) -> bool {
        self.at.is_some()
    }

    pub fn start(&mut self, now: u64) {
        if !self.active() {
            *self = Self {
                tries: 0,
                at: Some(now),
            };
        }
    }

    /// The bridge sent something. It is done once that was a check, else give it time to go on.
    pub fn heard(&mut self, checked: bool, now: u64) {
        if self.active() {
            self.at = (!checked).then_some(now + Self::WAIT_MS);
        }
    }

    pub fn poll(&mut self, now: u64) -> AskStep {
        if self.at.is_none_or(|at| now < at) {
            return AskStep::Nothing;
        }
        if self.tries == Self::TRIES {
            self.at = None;
            return AskStep::GiveUp;
        }
        self.tries += 1;
        self.at = Some(now + Self::WAIT_MS);
        AskStep::Send(self.tries == Self::TRIES)
    }
}

/// When a bridge turns to one of its remote relays. They share the radio, one exchange at a time.
#[derive(Default, Debug)]
pub struct Schedule {
    /// The revision of this relay's records for it that the remote relay is known to have seen.
    synced: Option<u64>,
    /// When to check again, and when the latest exchange began: uptime in milliseconds.
    due: u64,
    began: u64,
    pub failures: u32,
}

impl Schedule {
    /// A relay that did not answer lets the others go first unless they were served this much later.
    const YIELD_MS: u64 = 30_000;

    /// Whether an exchange is due with records at `revision`. The lowest rank goes first.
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
                End::Same | End::Stored | End::Refused => {
                    self.synced = Some(revision);
                    self.failures = 0;
                    interval
                }
                End::NoAnswer => {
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

    /// The mark of a remote relay's pairing with its bridge, while its radio is on.
    pub fn bridge_mark(&self) -> Option<PairingMark> {
        let links = if self.radio_enabled() {
            self.radio_links()
        } else {
            Vec::new()
        };
        links.iter().find(|l| l.role == Role::Remote)?.mark(self.id)
    }

    /// Pair with another relay, or change the pairing with it. A relay is a bridge to up to [`MAX_REMOTES`] others or
    /// the remote relay of a single one.
    pub fn add_radio_link(&mut self, link: LinkConfig) -> Result<()> {
        if link.peer == self.id.to_string() {
            return Err(Error::Settings);
        }
        // A relay enrolled by itself stays so. One managed through a bridge may be paired anew.
        if link.role == Role::Remote && self.managed() && !self.via_bridge() {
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

    /// End the pairing with `peer`. A relay managed through that bridge is on its own again.
    pub fn remove_radio_link(&mut self, peer: DeviceId, uptime: u64) -> Result<()> {
        let mut links = self.radio_links();
        let before = links.len();
        links.retain(|l| l.peer != peer.to_string());
        if links.len() == before {
            return Err(Error::NotFound);
        }
        self.leave_bridge(uptime)?;
        self.store_radio_links(&links)
    }

    fn store_radio_links(&mut self, links: &[LinkConfig]) -> Result<()> {
        let bytes = (!links.is_empty()).then(|| serde_json::to_vec(links)).transpose()?;
        self.store.set_radio_links(bytes.as_deref())?;
        self.sync_remotes();
        Ok(())
    }

    /// Local time's offset from UTC in minutes at `utc_ms`: by this relay's time zone, or the bridge's without one.
    pub fn offset_min(&self, utc_ms: u64) -> i16 {
        crate::timezone::Zone::parse(&self.state.settings.time_zone).map_or(self.bridge_offset_min, |zone| {
            zone.offset_min(i64::try_from(utc_ms / 1000).unwrap_or(0))
        })
    }
}

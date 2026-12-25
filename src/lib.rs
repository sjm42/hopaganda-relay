//! Standalone relay. The controller serializes commits from REST and MQTT.
//! Hardware owns transport lifetimes, peripherals, wall clock and NVS.
// First, so the crate's println! and eprintln! stamp every console line.
#[macro_use]
pub mod console;
mod api;
mod backup;
#[cfg(target_os = "espidf")]
mod device;
mod displays;
mod image;
pub use image::ImageFetch;
mod intake;
pub mod lora;
#[cfg(target_os = "espidf")]
pub use device::run;
pub mod managed;
pub mod package;
pub mod pairing;
pub mod radio;
mod remotes;
pub use remotes::{Exchange, RemotePublication, RemotesJob};
mod settings;
mod timezone;
mod upload;

use hopaganda_proto::{
    self as wire, Content, DeviceId, Message, Operation, Report, ReportResult, Target,
    state::{self, Decision, Delivery, Source},
};
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::{
    borrow::Cow,
    collections::{BTreeMap, VecDeque},
};

pub use api::{Action, OtaRequest, Request, Response, TlsProbe, ota_allowed};
pub use displays::{
    Address, ENROLL_WINDOW_S, LinkOutcome, MAX_DISPLAYS, PackageSource, RenderInput, Rendering, render,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAX_ARCHIVE: usize = 96 * 1024;
/// A full backup: the settings archive, the display associations and the BLE bonds, hex encoded.
pub const MAX_BACKUP: usize = 256 * 1024;
const MODEL: &str = "Wio-LR2021";
const SCHEMA: u16 = 1;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Error {
    Malformed,
    TooLarge,
    Target,
    Settings,
    Storage,
    Integrity,
    Version,
    Unauthorized,
    Forbidden,
    NotFound,
    Busy,
    Unsupported,
    /// Politburo owns this: refused while the relay is managed.
    Managed,
    /// The LoRa radio is not turned on in this relay's configuration.
    RadioOff,
    /// The LoRa pairings this relay has leave no room for this one.
    Paired,
}
pub type Result<T> = std::result::Result<T, Error>;

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Error::Malformed
    }
}
impl From<wire::Error> for Error {
    fn from(e: wire::Error) -> Self {
        match e {
            wire::Error::TooLarge => Error::TooLarge,
            wire::Error::TargetMismatch => Error::Target,
            wire::Error::UnsupportedTemplate => Error::Unsupported,
            _ => Error::Malformed,
        }
    }
}

/// A failed replacement must leave the previous committed bytes readable.
pub trait Store {
    fn replace(&mut self, data: &[u8]) -> Result<()>;
    /// Replace the display association record, kept apart from content and settings.
    fn replace_displays(&mut self, data: &[u8]) -> Result<()>;
    fn digest(&self, bytes: &[u8]) -> Result<[u8; 32]>;
    /// Sixteen random bytes, for a token hash salt.
    fn salt(&mut self) -> [u8; 16];
    /// Fingerprint of the authenticated link key in the local BLE bond store, separate from the public pairing mark.
    fn display_bond(&self, address: Address) -> Option<wire::managed::Fingerprint>;
    /// The BLE stack's bond store, entry by entry: NVS key and blob. Empty where there is no stack.
    fn bonds(&self) -> Result<Vec<(String, Vec<u8>)>>;
    /// Replace the bond store with these entries at the next start, before the BLE stack runs.
    fn restore_bonds(&mut self, bonds: &[(String, Vec<u8>)]) -> Result<()>;
    /// Run as this device from the next start: its MAC addresses, BLE identity and device ID. A factory reset returns
    /// to the hardware's own.
    fn adopt_identity(&mut self, id: DeviceId) -> Result<()>;
    /// The digest of the last full backup Politburo acknowledged, kept apart from the record it describes.
    fn uploaded_backup(&self) -> Option<[u8; 32]>;
    fn set_uploaded_backup(&mut self, digest: [u8; 32]) -> Result<()>;
    /// Whether this relay may use its LoRa radio. Kept apart from the settings: it says that an antenna is attached to
    /// this very device, so it must not travel in a backup. False when unset or unreadable.
    fn radio_enabled(&self) -> bool;
    fn set_radio_enabled(&mut self, enabled: bool) -> Result<()>;
    /// The pairings with other relays over LoRa, with their keys.
    fn radio_links(&self) -> Option<Vec<u8>>;
    fn set_radio_links(&mut self, links: Option<&[u8]>) -> Result<()>;
}

/// The relay default as stored: `{"set": text}`, `"blank"`, `"remove_override"` or a template such as
/// `{"wifi": {...}}`. Records from before templates read unchanged.
type Directive = Operation<'static>;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    schema: u16,
    model: String,
    device: String,
    firmware: String,
    settings: Settings,
    revision: u64,
    issued_at: Option<u64>,
    directive: Directive,
    sources: BTreeMap<String, [u8; 32]>,
    /// Absent until the relay is first enrolled, so standalone records stay readable by older firmware.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed: Option<managed::Managed>,
}

#[derive(Serialize)]
struct Archive {
    state: Snapshot,
    sha256: [u8; 32],
}

/// An archive as read: the digest covers the state exactly as it was written. Decoding and re-encoding would add
/// fields newer firmware knows with their defaults, and an older record would no longer match its digest.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredArchive<'a> {
    #[serde(borrow)]
    state: &'a serde_json::value::RawValue,
    sha256: [u8; 32],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Editor {
    template_id: u16,
    template_revision: u16,
    values: hopaganda_proto::json::Strict,
}

fn editor(bytes: &[u8]) -> Result<Directive> {
    // Information pairs are arrays; the shared decoder rejects a positional record or `values`.
    guard_json(bytes, true)?;
    if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(Error::Malformed);
    }
    let value: Editor = serde_json::from_slice(bytes)?;
    hopaganda_proto::json::operation(value.template_id, value.template_revision, value.values.0).map_err(|e| match e {
        hopaganda_proto::Error::UnsupportedTemplate => Error::Unsupported,
        hopaganda_proto::Error::TooLarge => Error::TooLarge,
        _ => Error::Malformed,
    })
}

// Keep parsing depth well below the task stack limit.
pub(crate) fn guard_json(bytes: &[u8], arrays: bool) -> Result<()> {
    let (mut quote, mut escape, mut depth) = (false, false, 0i32);
    for &b in bytes {
        if escape {
            escape = false;
            continue;
        }
        if quote && b == b'\\' {
            escape = true;
            continue;
        }
        if b == b'"' {
            quote = !quote;
            continue;
        }
        if !quote {
            match b {
                b'[' if !arrays => return Err(Error::Malformed),
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth -= 1,
                _ => {}
            }
            if !(0..=8).contains(&depth) {
                return Err(Error::Malformed);
            }
        }
    }
    Ok(())
}

pub struct Relay<S> {
    store: S,
    id: DeviceId,
    state: Snapshot,
    /// What happened lately and at which uptime. In RAM only.
    events: VecDeque<(u64, Cow<'static, str>)>,
    displays: displays::Displays,
    /// Tokens already checked against the settings, by SHA-256: whether each is the admin and the content token.
    /// Hashed tokens take a tenth of a second to check. Cleared when settings change.
    tokens: Vec<([u8; 32], bool, bool)>,
    /// The default changed; the board flashes the LED once and clears this.
    pub content_changed: bool,
    pub report_pending: bool,
    /// The broker granted the `relay/R/command` subscription in this session, so the status offers pairing from
    /// Politburo.
    pub remote_pairing: bool,
    /// An enrollment with Politburo in progress or just ended. In RAM only.
    attempt: Option<managed::Attempt>,
    /// Refusals and pending reports of the managed intake. In RAM only.
    pub intake: intake::Intake,
    /// Politburo's copy of the full backup. In RAM, but for the acknowledged digest.
    uploads: upload::Uploads,
    /// The relay image from Politburo: retries and a pending restart. In RAM.
    images: image::Images,
    /// The running image's short build, the first four bytes of its ELF SHA-256 in hex, as the boot log prints it.
    /// Set by the device at start and reported to Politburo.
    pub build: Option<String>,
    /// Local time's offset from UTC as the LoRa bridge last sent it, for a relay without a time zone of its own.
    pub bridge_offset_min: i16,
    /// Bridge: what it carries for its remote relays. In RAM only.
    remotes: remotes::Remotes,
    /// Remote relay: what its bridge has heard. In RAM only.
    reports: remotes::Reports,
    /// A pairing over LoRa under way or just ended. In RAM only.
    pairing: Option<pairing::Pairing>,
}

impl<S: Store> Relay<S> {
    pub fn open(id: DeviceId, store: S, bytes: Option<&[u8]>) -> Result<Self> {
        let state = Snapshot {
            schema: SCHEMA,
            device: id.to_string(),
            model: MODEL.into(),
            firmware: VERSION.into(),
            settings: Settings::default(),
            revision: 0,
            issued_at: None,
            directive: Operation::RemoveOverride,
            sources: BTreeMap::new(),
            managed: None,
        };
        let mut relay = Self {
            store,
            id,
            state,
            events: VecDeque::new(),
            displays: displays::Displays::default(),
            tokens: Vec::new(),
            content_changed: false,
            bridge_offset_min: 0,
            report_pending: false,
            remote_pairing: false,
            attempt: None,
            intake: intake::Intake::default(),
            uploads: upload::Uploads::default(),
            images: image::Images::default(),
            build: None,
            remotes: remotes::Remotes::default(),
            reports: remotes::Reports::default(),
            pairing: None,
        };
        if let Some(record) = bytes {
            relay.state = relay.verify(record)?;
        }
        relay.sync_remotes();
        relay.event(0, "Boot");
        Ok(relay)
    }

    fn event(&mut self, uptime: u64, detail: impl Into<Cow<'static, str>>) {
        if self.events.len() == 64 {
            self.events.pop_front();
        }
        self.events.push_back((uptime, detail.into()));
    }

    fn record(&self, state: &Snapshot) -> Result<Vec<u8>> {
        let sha256 = self.store.digest(&serde_json::to_vec(state)?)?;
        let bytes = serde_json::to_vec(&Archive {
            state: state.clone(),
            sha256,
        })?;
        if bytes.len() > MAX_ARCHIVE {
            return Err(Error::TooLarge);
        }
        Ok(bytes)
    }

    fn verify(&self, data: &[u8]) -> Result<Snapshot> {
        self.verify_archive(data, Some(self.id))
    }

    fn verify_archive(&self, data: &[u8], expected_device: Option<DeviceId>) -> Result<Snapshot> {
        if data.len() > MAX_ARCHIVE {
            return Err(Error::TooLarge);
        }
        self.verify_archive_unbounded(data, expected_device)
    }

    /// [`Self::verify_archive`] for the settings part of a backup, whose size the backup limit already bounds.
    fn verify_archive_unbounded(&self, data: &[u8], expected_device: Option<DeviceId>) -> Result<Snapshot> {
        guard_json(data, true)?;
        let stored: StoredArchive<'_> = serde_json::from_slice(data)?;
        if self.store.digest(stored.state.get().as_bytes())? != stored.sha256 {
            return Err(Error::Integrity);
        }
        let state: Snapshot = serde_json::from_str(stored.state.get())?;
        let device = state.device.parse::<DeviceId>().map_err(|_| Error::Version)?;
        // A previous slot must still be able to read a compatible trial record.
        if !ota_allowed(&state.firmware, &state.firmware)
            || state.schema != SCHEMA
            || state.model != MODEL
            || state.device != device.to_string()
            || expected_device.is_some_and(|expected| device != expected)
        {
            return Err(Error::Version);
        }
        state.settings.validate()?;
        let topics = Self::topics(device, &state.settings);
        if state.sources.len() > 3 || state.sources.keys().any(|topic| !topics.contains(topic)) {
            return Err(Error::Integrity);
        }
        if state.revision == 0 {
            if state.directive != Operation::RemoveOverride || state.issued_at.is_some() || !state.sources.is_empty() {
                return Err(Error::Integrity);
            }
        } else {
            wire::encoded_len(&Message::Content(Content {
                target: Target::Relay(device),
                ..self.content(&state)
            }))?;
        }
        Ok(state)
    }

    fn commit(&mut self, mut next: Snapshot) -> Result<()> {
        if next == self.state {
            return Ok(());
        }
        next.firmware = VERSION.into();
        let data = self.record(&next)?;
        self.store.replace(&data)?;
        if next.settings != self.state.settings {
            self.tokens.clear();
        }
        self.state = next;
        Ok(())
    }

    /// Whether `token` is the admin token and whether it is the content token. Remembers recent answers.
    fn token_grants(&mut self, token: &str) -> (bool, bool) {
        if token.is_empty() {
            return (false, false);
        }
        let Ok(key) = self.store.digest(token.as_bytes()) else {
            return (false, false);
        };
        if let Some(&(_, admin, content)) = self.tokens.iter().find(|(k, ..)| *k == key) {
            return (admin, content);
        }
        let settings = &self.state.settings;
        let admin = settings.admin_token.verify(token);
        let content = !admin && settings.content_token.verify(token);
        if self.tokens.len() >= 8 {
            self.tokens.remove(0);
        }
        self.tokens.push((key, admin, content));
        (admin, content)
    }

    fn content<'a>(&self, state: &'a Snapshot) -> Content<'a> {
        Content {
            target: Target::Relay(self.id),
            revision: state.revision,
            issued_at: state.issued_at,
            operation: state.directive.clone(),
        }
    }

    /// What displays show while no default is set: the welcome text, else the relay's name and ID.
    pub fn welcome_text(&self) -> String {
        if self.state.settings.welcome.is_empty() {
            format!("Hopaganda\n{}", self.id)
        } else {
            self.state.settings.welcome.clone()
        }
    }

    pub fn acceptance(&self) -> Result<Vec<u8>> {
        Ok(wire::encode(&Message::Report(Report {
            relay: self.id,
            target: Target::Relay(self.id),
            revision: self.state.revision,
            result: ReportResult::Accepted,
        }))?)
    }

    fn topics(device: DeviceId, settings: &Settings) -> [String; 3] {
        ["", "/json", "/text"].map(|suffix| format!("{}/relay/{device}/set{suffix}", settings.mqtt.root))
    }

    pub fn mqtt(
        &mut self,
        topic: &str,
        payload: &[u8],
        retained: bool,
        uptime: u64,
        utc: Option<u64>,
    ) -> Result<Decision> {
        if payload.is_empty() {
            return Ok(Decision::Ignore);
        }
        if payload.len() > 16384 {
            return Err(Error::TooLarge);
        }
        if self.managed() {
            return Err(Error::Managed);
        }
        let topics = Self::topics(self.id, &self.state.settings);
        let directive = if topic == topics[0] {
            wire::decode_content(payload, Target::Relay(self.id))?
                .operation
                .into_owned()
        } else if topic == topics[1] {
            editor(payload)?
        } else if topic == topics[2] {
            Operation::PlainText(str::from_utf8(payload).map_err(|_| Error::Malformed)?.to_owned().into())
        } else {
            return Err(Error::Target);
        };
        let digest = self.store.digest(payload)?;
        self.submit(directive, Some((topic, digest, retained)), uptime, utc)
    }

    fn submit(
        &mut self,
        directive: Directive,
        source: Option<(&str, [u8; 32], bool)>,
        uptime: u64,
        utc: Option<u64>,
    ) -> Result<Decision> {
        let mut next = self.state.clone();
        next.directive = directive;
        let delivery = match &source {
            Some((topic, digest, true)) => Delivery::Retained {
                incoming: Source {
                    topic,
                    fingerprint: digest,
                },
                last_for_topic: self.state.sources.get(*topic).map(|d| Source { topic, fingerprint: d }),
            },
            _ => Delivery::Live,
        };
        let current = (self.state.revision != 0).then(|| self.content(&self.state));
        let decision = state::standalone(current.as_ref(), &self.content(&next), delivery)?;
        if decision == Decision::Ignore {
            return Ok(decision);
        }
        if decision == Decision::Replace {
            next.revision = next.revision.checked_add(1).ok_or(Error::Version)?;
            next.issued_at = utc;
            wire::encoded_len(&Message::Content(self.content(&next)))?;
        }
        if let Some((topic, fingerprint, _)) = source {
            next.sources.insert(topic.into(), fingerprint);
        }
        self.commit(next)?;
        if decision == Decision::Replace {
            self.content_changed = true;
            self.event(uptime, format!("New content stored, revision {}", self.state.revision));
        }
        self.report_pending = true;
        Ok(decision)
    }
}

/// The Wi-Fi transmit power for an access point heard at `rssi` dBm, in quarters of a dBm as ESP-IDF counts, given the
/// power `now`. At full power a relay heard at -27 dBm, right next to its access point, sent 15 times slower than at
/// 11 dBm: the access point was overdriven.
pub fn wifi_power(rssi: i32, now: i8) -> i8 {
    const FULL: i8 = 80;
    const NEAR: i8 = 44;
    match rssi {
        -39..0 => NEAR,
        // Between the limits things stay as they are.
        -49..=-40 if now == NEAR => NEAR,
        _ => FULL,
    }
}

#[cfg(test)]
mod tests;

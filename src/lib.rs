//! Standalone relay. The controller serializes commits from REST and MQTT.
//! Hardware owns transport lifetimes, peripherals, wall clock and NVS.
// First, so the crate's println! and eprintln! stamp every console line.
#[macro_use]
pub mod console;
mod api;
#[cfg(target_os = "espidf")]
mod device;
mod displays;
#[cfg(target_os = "espidf")]
pub use device::run;
mod settings;

use hopaganda_proto::{
    self as wire, Content, DeviceId, Message, Operation, Report, ReportResult, Target,
    state::{self, Decision, Delivery, Source},
};
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::collections::{BTreeMap, VecDeque};

pub use api::{Action, Request, Response, ota_allowed};
pub use displays::{Address, ENROLL_WINDOW_S, LinkOutcome, MAX_DISPLAYS, RenderInput, Rendering, render};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAX_ARCHIVE: usize = 96 * 1024;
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
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    state: Snapshot,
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
fn guard_json(bytes: &[u8], arrays: bool) -> Result<()> {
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
    events: VecDeque<(u64, &'static str)>,
    displays: displays::Displays,
    pub preview: bool,
    pub report_pending: bool,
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
        };
        let mut relay = Self {
            store,
            id,
            state,
            events: VecDeque::new(),
            displays: displays::Displays::default(),
            preview: false,
            report_pending: false,
        };
        if let Some(record) = bytes {
            relay.state = relay.verify(record)?;
        }
        relay.event(0, "Boot");
        Ok(relay)
    }

    fn event(&mut self, uptime: u64, detail: &'static str) {
        if self.events.len() == 64 {
            self.events.pop_front();
        }
        self.events.push_back((uptime, detail));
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
        guard_json(data, true)?;
        let Archive { state, sha256 } = serde_json::from_slice(data)?;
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
        if self.store.digest(&serde_json::to_vec(&state)?)? != sha256 {
            return Err(Error::Integrity);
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
        self.state = next;
        Ok(())
    }

    fn content<'a>(&self, state: &'a Snapshot) -> Content<'a> {
        Content {
            target: Target::Relay(self.id),
            revision: state.revision,
            issued_at: state.issued_at,
            operation: state.directive.clone(),
        }
    }

    pub fn preview_text(&self) -> String {
        let lines = |parts: &[&str]| {
            parts
                .iter()
                .filter(|p| !p.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join("\n")
        };
        match &self.state.directive {
            Operation::PlainText(text) => text.to_string(),
            Operation::Blank => String::new(),
            Operation::RemoveOverride if self.state.settings.welcome.is_empty() => format!("Hopaganda\n{}", self.id),
            Operation::RemoveOverride => self.state.settings.welcome.clone(),
            Operation::Announcement(a) => lines(&[&a.title, &a.body, a.footer.as_deref().unwrap_or("")]),
            // The OLED is a viewer beside the relay: the passphrase stays on the displays.
            Operation::Wifi(w) => lines(&[w.heading.as_deref().unwrap_or("Guest Wi-Fi"), &w.ssid]),
            Operation::TextQr(t) => lines(&[&t.body, "[QR code]"]),
            Operation::Information(i) => {
                let pairs: Vec<String> = i.pairs.iter().map(|(l, v)| format!("{l}: {v}")).collect();
                let mut all = vec![i.title.as_ref()];
                all.extend(pairs.iter().map(String::as_str));
                lines(&all)
            }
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
            self.preview = true;
            self.event(uptime, "Default persisted");
        }
        self.report_pending = true;
        Ok(decision)
    }
}

/// Markup colour tags, as the renderer knows them.
#[cfg(any(test, target_os = "espidf"))]
const COLOURS: [(&str, &str); 5] = [
    ("[black]", "[/black]"),
    ("[red]", "[/red]"),
    ("[yellow]", "[/yellow]"),
    ("[blue]", "[/blue]"),
    ("[green]", "[/green]"),
];

/// Strip only matched, supported styles from the diagnostic preview.
#[cfg(any(test, target_os = "espidf"))]
fn oled_text(input: &str) -> String {
    let mut output = String::new();
    for (i, line) in input.split('\n').enumerate() {
        if i != 0 {
            output.push('\n')
        }
        let mut tail = line
            .strip_prefix("## ")
            .or_else(|| line.strip_prefix("# "))
            .unwrap_or(line);
        while let Some(pos) = tail.find(['*', '[']) {
            output.push_str(&tail[..pos]);
            tail = &tail[pos..];
            let colour = COLOURS.iter().find(|c| tail.starts_with(c.0));
            let (opening, closing) = if let Some(&(opening, closing)) = colour {
                (opening, closing)
            } else if tail.starts_with("***") {
                ("***", "***")
            } else if tail.starts_with("**") {
                ("**", "**")
            } else if tail.starts_with('*') {
                ("*", "*")
            } else {
                output.push('[');
                tail = &tail[1..];
                continue;
            };
            tail = &tail[opening.len()..];
            if let Some((text, rest)) = tail.split_once(closing) {
                output.push_str(text);
                tail = rest;
            } else {
                output.push_str(opening);
            }
        }
        output.push_str(tail);
    }
    output
}

#[cfg(test)]
mod tests;

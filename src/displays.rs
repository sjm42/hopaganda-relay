// SPDX-License-Identifier: MIT
//! Displays bound to this relay and the BLE link rules. The BLE stack keeps the bond keys; this record keeps which display
//! each bonded identity address belongs to, with its capabilities. Runtime check-in status is not persisted.
use super::*;
use hopaganda_proto::{
    firmware::{BLOCK_BYTES, DISPLAY_PROJECT, Header, app_build},
    link::{
        self, Features, FirmwareOffer, FrameOffer, FrameState, Hello, MAX_CHUNK_BYTES, PowerTimes, Reject,
        Request as LinkRequest, Response as LinkResponse, SettingsOffer, SettingsState,
    },
    managed::{self as central, Fingerprint},
    settings::{self as display_settings, Field as SettingsField},
};
use hopaganda_render::{Branding, Document, Field, Format, Profile, RenderError, Warning};
use serde_json::{Value, json};
use std::sync::Arc;

pub const MAX_DISPLAYS: usize = 64;
/// How long an opened enrollment window accepts one new display.
pub const ENROLL_WINDOW_S: u64 = 300;
/// Failed pairings before an enrollment window closes, so a code cannot be guessed by retrying.
const MAX_PAIRING_FAILURES: u8 = 3;
/// Recent Politburo commands, so a QoS 1 duplicate is not acted on twice.
const SEEN_COMMANDS: usize = 16;
/// Command reports waiting for the broker; older ones are dropped first.
const MAX_COMMAND_REPORTS: usize = 16;
const DISPLAYS_SCHEMA: u16 = 1;

/// A BLE identity address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Address {
    /// Most significant byte first, as printed.
    pub bytes: [u8; 6],
    pub random: bool,
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [a, b, c, d, e, g] = self.bytes;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")?;
        if self.random { f.write_str(" (random)") } else { Ok(()) }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Association {
    id: String,
    address: Address,
    /// The local link key fingerprint and the independent mark reported to Politburo.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bond_fingerprint: Option<Fingerprint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bond: Option<central::PairingMark>,
    model: String,
    firmware: String,
    width: u16,
    height: u16,
    format: u8,
    features: u32,
    enrolled_at: Option<u64>,
    /// The operator removed the display. It is told at its next check-in, then forgotten.
    removing: bool,
    /// The operator's name for the display, sent to it as its hostname. Stored only when set, so the record stays
    /// readable by relay firmware from before names.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    name: String,
    /// The operator asked the display to drop its local settings. Told at its next check-in, then cleared.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    reset_local: bool,
    /// The operator asked the display to enter maintenance. Told at its next check-in, then cleared.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    maintenance: bool,
}

impl Association {
    /// What to render for this display, if this relay can.
    fn panel(&self) -> Option<Profile> {
        let panel = Profile {
            width: self.width,
            height: self.height,
            format: Format::from_id(self.format)?,
        };
        // The size of both panels so far. A display does not get to choose how much memory a rendering takes.
        let known = Profile::e1002();
        ((panel.width, panel.height) == (known.width, known.height)).then_some(panel)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    schema: u16,
    displays: Vec<Association>,
    sha256: [u8; 32],
}

#[derive(Clone)]
struct Seen {
    uptime_s: u64,
    utc: Option<u64>,
    /// The display as this relay receives it.
    rssi_dbm: Option<i8>,
    /// This relay as the display receives it, from its `Hello`.
    relay_rssi_dbm: Option<i8>,
    /// The running image's ELF SHA-256, from displays that report it.
    build: Option<[u8; 32]>,
    battery_mv: Option<u16>,
    power: Option<link::Power>,
    /// When that last changed, from displays that tell. Kept over later check-ins until the display tells again.
    power_times: PowerTimes,
    start: &'static str,
    stored: Option<FrameState>,
    applied: Option<FrameState>,
    /// The fingerprint last offered to this display, which its `Fetch` requests must still match.
    offered: Option<[u8; 32]>,
    /// The revision the display confirmed with `Stored` since the relay started.
    transferred: Option<u64>,
    /// The relay settings the display holds and its local fields, from displays that take settings.
    settings: Option<SettingsState>,
    /// The display's address while it serves its maintenance page on station Wi-Fi.
    address: Option<[u8; 4]>,
}

/// What every display shows in standalone mode: the relay's default content, with `RemoveOverride` resolved to the
/// welcome or identification text.
pub type RenderInput = Operation<'static>;

/// The current default content rendered for one kind of panel. Held in RAM only, never persisted, and replaced when
/// the content changes.
pub struct Rendering {
    input: RenderInput,
    revision: u64,
    fingerprint: [u8; 32],
    panel: Profile,
    pub(crate) stream: Vec<u8>,
    /// Renderer warnings in words, such as truncated text.
    warnings: Vec<String>,
}

impl Rendering {
    pub fn bytes(&self) -> usize {
        self.stream.len()
    }
}

fn field(field: Field) -> &'static str {
    match field {
        Field::Text | Field::Body => "text",
        Field::Title => "title",
        Field::Footer => "footer",
        Field::Heading => "heading",
        Field::NetworkLabel => "network label",
        Field::PasswordLabel => "password label",
        Field::ScanInstruction => "scan instruction",
        Field::Ssid => "network name",
        Field::Passphrase => "password",
        Field::QrText => "QR text",
        Field::Label => "label",
        Field::Value => "value",
    }
}

fn failure(error: RenderError) -> String {
    match error {
        RenderError::InvalidSsid => "The network name must be 1–32 bytes.".into(),
        RenderError::InvalidPassphrase => "The password must be 8–63 characters, or 64 hexadecimal digits.".into(),
        RenderError::UnsupportedCredentialCharacter { field: f } => {
            format!(
                "The {} contains a character the display cannot show unambiguously.",
                field(f)
            )
        }
        RenderError::CredentialsDoNotFit => "The network name and password do not fit beside the QR code.".into(),
        RenderError::EmptyQr => "The QR text is empty.".into(),
        RenderError::QrTooLarge | RenderError::QrTooDense => "The QR text is too long for a readable code.".into(),
        other => format!("Rendering failed: {other}"),
    }
}

fn warning(warning: &Warning) -> String {
    match warning {
        Warning::Truncated { field: f } => format!("The {} did not fit and was cut short.", field(*f)),
        Warning::MissingGlyph { field: f, codepoint } => match char::from_u32(*codepoint) {
            Some(c) => format!("The {} uses “{c}”, which the font lacks.", field(*f)),
            None => format!("The {} uses a character the font lacks.", field(*f)),
        },
        _ => "More warnings were left out.".into(),
    }
}

/// Render default content for `panel` in its native landscape orientation. Pure CPU work: run it without locks.
/// Fails with a message for the page.
pub fn render(input: &RenderInput, revision: u64, panel: Profile) -> std::result::Result<Rendering, String> {
    let rendered = Document::with_operation(input, |document| {
        let document = document.unwrap_or(Document::Blank);
        hopaganda_render::render(&document, &panel, &Branding::built_in())
    })
    .map_err(failure)?;
    let frame = rendered.frame;
    let stream = frame.compress();
    if stream.is_empty() || stream.len() > link::MAX_STREAM_BYTES as usize {
        return Err("The compressed frame is too large for transfer.".into());
    }
    Ok(Rendering {
        input: input.clone(),
        revision: revision.max(1),
        fingerprint: frame.fingerprint(),
        panel,
        stream,
        warnings: rendered.warnings.iter().map(warning).collect(),
    })
}

/// The bytes of a package: in the relay's flash, mapped into memory.
type PackageBytes = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// A display firmware package held for displays to fetch.
pub struct Package {
    /// Where it came from: the URL, or `politburo:` and the digest.
    url: String,
    bytes: PackageBytes,
    digest: [u8; 32],
    model: String,
    version: String,
    /// The image's ELF SHA-256, from its application descriptor in the first block.
    build: Option<[u8; 32]>,
    image_bytes: u32,
    /// When it was fetched. `None` when it was in flash already as the relay started.
    fetched_s: Option<u64>,
}

impl Package {
    fn bytes(&self) -> &[u8] {
        (*self.bytes).as_ref()
    }
}

/// What a package's header and first block say.
struct Contents {
    model: String,
    version: String,
    image_bytes: u32,
    build: Option<[u8; 32]>,
}

/// Why a package is refused.
struct Refusal {
    message: String,
    /// The file Politburo named is wrong: not fetched again until the settings name another.
    lasting: bool,
}

/// Where the display firmware package comes from.
pub enum PackageSource {
    /// The local URL, while standalone.
    Url(String),
    /// Politburo's device listener, by digest, while managed.
    Politburo {
        to: crate::upload::Listener,
        sha256: [u8; 32],
        bytes: u32,
    },
}

impl PackageSource {
    /// The name the held package keeps: the URL, or `politburo:` and the digest.
    pub fn label(&self) -> String {
        match self {
            PackageSource::Url(url) => url.clone(),
            PackageSource::Politburo { sha256, .. } => format!("politburo:{}", full_hex(sha256)),
        }
    }
}

/// The first four bytes of a build in hex: what consoles and pages show, as the ESP-IDF boot log prints it.
pub fn short_build(build: &[u8; 32]) -> String {
    build[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// A display's power state as the API names it.
pub(crate) fn power_name(power: link::Power) -> &'static str {
    match power {
        link::Power::Battery => "battery",
        link::Power::Charging => "charging",
        link::Power::Charged => "charged",
        link::Power::External => "external",
    }
}

fn full_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One display's firmware transfer, as far as its fetches show.
#[derive(Clone)]
struct Update {
    version: String,
    build: Option<[u8; 32]>,
    digest: [u8; 32],
    /// Bytes of the package the display has fetched, counted to the furthest chunk.
    done: u32,
    total: u32,
    began_s: u64,
    last_s: u64,
    /// The display checked in running the version afterwards.
    installed: bool,
}

struct Enrollment {
    passkey: u32,
    until: u64,
    /// The address that completed pairing in this window and may now introduce itself.
    paired: Option<Address>,
    failures: u8,
    /// The Politburo command that opened this window, if it did not come from the local page.
    request: Option<u64>,
}

#[derive(Default)]
pub(crate) struct Displays {
    list: Vec<Association>,
    seen: BTreeMap<String, Seen>,
    enrollment: Option<Enrollment>,
    /// Displays that enrolled in a window opened by Politburo, with its request, until Politburo approves them. RAM
    /// only: after a restart such a display waits under Pending like one paired locally.
    requests: BTreeMap<String, u64>,
    /// Politburo commands already handled: request and whether it was a cancel.
    seen_commands: std::collections::VecDeque<(u64, bool)>,
    /// `relay/R/command/reported` payloads waiting for the broker.
    command_reports: Vec<central::CommandReport>,
    /// Bonds the BLE layer should delete once the peer has disconnected, or at once if it is not connected.
    forget: Vec<Address>,
    /// The stored record could not be read. Keep it untouched and refuse changes.
    locked: bool,
    /// The content rendered for each kind of panel among the displays.
    renderings: Vec<Rendering>,
    /// Why the content of this revision cannot be rendered.
    failure: Option<(RenderInput, u64, String)>,
    /// The last page preview of unsaved content: never offered to displays.
    preview: Option<Rendering>,
    /// Display firmware fetched from the configured URL or from Politburo.
    package: Option<Package>,
    /// The relay's flash has no partition for a package.
    no_package_room: bool,
    /// A package from Politburo refused by size, digest or header, by source label: not fetched again until the
    /// settings name another file.
    invalid: Option<String>,
    /// Why the last package fetch failed.
    package_error: Option<String>,
    /// The page asked to fetch the package again although the URL is unchanged.
    refetch: bool,
    updates: BTreeMap<String, Update>,
    /// The one display allowed a firmware transfer now, and the uptime of its last offer or fetch.
    firmware_slot: Option<(String, u64)>,
    /// The exchange being answered turned a display's firmware question away because another display holds the slot.
    firmware_waited: bool,
    /// Displays whose `relay/R/display/D/status` changed since the managed session last published it.
    status_pending: std::collections::BTreeSet<String>,
}

/// A firmware transfer holds the slot this long after its last offer or fetch, longer than a display keeps resuming.
/// Two at once crashed the BLE controller in ROM (`rwble.c` 513): each runs at the fastest connection interval beside
/// the relay's Wi-Fi.
const FIRMWARE_SLOT_S: u64 = link::FIRMWARE_TURN_S;

/// What the BLE layer should do after answering an exchange.
#[derive(Debug, PartialEq, Eq)]
pub enum LinkOutcome {
    Continue,
    /// Delete this bond when the connection closes.
    ForgetOnDisconnect(Address),
    /// Firmware is on offer for this display, but another display holds the transfer slot.
    FirmwareWaits,
}

fn start_name(start: link::Start) -> &'static str {
    match start {
        link::Start::PowerUp => "power-up",
        link::Start::Reset => "reset",
        link::Start::Abnormal => "abnormal reset",
        link::Start::Timer => "timer",
        link::Start::Button => "button",
        link::Start::Maintenance => "maintenance",
    }
}

fn revision(state: Option<FrameState>) -> Option<u64> {
    state.map(|s| s.revision)
}

fn reply(response: LinkResponse<'_>) -> Vec<u8> {
    // Responses built here are within the link limits by construction.
    link::encode_response(&response).unwrap_or_default()
}

impl<S: Store> Relay<S> {
    /// Load the association record. A record that fails verification stays on flash and locks BLE changes.
    pub fn load_displays(&mut self, bytes: Option<&[u8]>) {
        let Some(bytes) = bytes else { return };
        match self.verify_displays(bytes) {
            Ok(list) => self.displays.list = list,
            Err(_) => {
                self.displays.locked = true;
                self.event(0, "Display associations unreadable");
            }
        }
    }

    fn verify_displays(&self, bytes: &[u8]) -> Result<Vec<Association>> {
        if bytes.len() > MAX_ARCHIVE {
            return Err(Error::TooLarge);
        }
        guard_json(bytes, true)?;
        let archive: Archive = serde_json::from_slice(bytes)?;
        if archive.schema != DISPLAYS_SCHEMA {
            return Err(Error::Version);
        }
        if self.store.digest(&serde_json::to_vec(&archive.displays)?)? != archive.sha256 {
            return Err(Error::Integrity);
        }
        if archive.displays.len() > MAX_DISPLAYS || archive.displays.iter().any(|d| d.id.parse::<DeviceId>().is_err()) {
            return Err(Error::Integrity);
        }
        Ok(archive.displays)
    }

    /// The association record as stored, for a backup. `None` while the stored record is unreadable.
    pub(crate) fn displays_archive(&self) -> Result<Option<Vec<u8>>> {
        if self.displays.locked {
            return Ok(None);
        }
        let sha256 = self.store.digest(&serde_json::to_vec(&self.displays.list)?)?;
        Ok(Some(serde_json::to_vec(&Archive {
            schema: DISPLAYS_SCHEMA,
            displays: self.displays.list.clone(),
            sha256,
        })?))
    }

    /// Check an association record from a backup before anything is written.
    pub(crate) fn check_displays_archive(&self, bytes: &[u8]) -> Result<()> {
        self.verify_displays(bytes).map(|_| ())
    }

    /// Store a checked association record from a backup, replacing even an unreadable one.
    pub(crate) fn restore_displays(&mut self, bytes: &[u8]) -> Result<()> {
        let list = self.verify_displays(bytes)?;
        self.store.replace_displays(bytes)?;
        self.displays.list = list;
        self.displays.locked = false;
        self.displays.seen.clear();
        Ok(())
    }

    fn commit_displays(&mut self, list: Vec<Association>) -> Result<()> {
        if self.displays.locked {
            return Err(Error::Storage);
        }
        let sha256 = self.store.digest(&serde_json::to_vec(&list)?)?;
        let bytes = serde_json::to_vec(&Archive {
            schema: DISPLAYS_SCHEMA,
            displays: list.clone(),
            sha256,
        })?;
        if bytes.len() > MAX_ARCHIVE {
            return Err(Error::TooLarge);
        }
        self.store.replace_displays(&bytes)?;
        self.displays.list = list;
        Ok(())
    }

    pub fn display_count(&self) -> usize {
        self.displays.list.len()
    }

    /// Bind legacy records to the keys already on this relay, before BLE accepts connections.
    pub fn bind_legacy_display_bonds(&mut self) -> Result<()> {
        let mut list = self.displays.list.clone();
        for display in &mut list {
            if display.bond_fingerprint.is_none() && display.bond.is_none() {
                display.bond_fingerprint = self.store.display_bond(display.address);
                if display.bond_fingerprint.is_none() {
                    // This association cannot inherit legacy approval if a new key appears after a reboot.
                    display.bond = Some(central::PairingMark(self.random_bytes()));
                }
            }
        }
        if list != self.displays.list
            && let Err(error) = self.commit_displays(list)
        {
            // No pairing window may open until the legacy bindings have been recorded.
            self.displays.locked = true;
            return Err(error);
        }
        Ok(())
    }

    /// The bound displays, offered to Politburo for import at enrollment. Displays being removed are left out.
    pub(crate) fn display_imports(&self) -> Vec<hopaganda_proto::managed::DisplayImport> {
        self.displays
            .list
            .iter()
            .filter(|a| !a.removing && a.bond_fingerprint.is_some())
            .filter_map(|a| {
                Some(hopaganda_proto::managed::DisplayImport {
                    display: a.id.parse().ok()?,
                    bond: a.bond,
                    name: a.name.clone(),
                    model: a.model.clone(),
                    firmware: a.firmware.clone(),
                })
            })
            .collect()
    }

    /// A display for people: its name, if it has one, and its ID.
    fn display_label(&self, id: &str) -> String {
        match self.displays.list.iter().find(|d| d.id == id) {
            Some(d) if !d.name.is_empty() => format!("{} ({id})", d.name),
            _ => id.to_owned(),
        }
    }

    /// The passkey of an open enrollment window. Closes an expired window.
    pub fn enrolling(&mut self, uptime: u64) -> Option<u32> {
        if self.displays.enrollment.as_ref().is_some_and(|e| uptime >= e.until) {
            if let Some(request) = self.displays.enrollment.take().and_then(|e| e.request) {
                self.command_report(request, central::CommandState::Expired, None, 0, None);
            }
            self.event(uptime, "Enrollment window closed");
        }
        self.displays.enrollment.as_ref().map(|e| e.passkey)
    }

    /// Close the window, telling Politburo when its command opened it.
    fn cancel_enrollment(&mut self, uptime: u64) {
        if let Some(enrollment) = self.displays.enrollment.take() {
            if let Some(request) = enrollment.request {
                self.command_report(
                    request,
                    central::CommandState::Cancelled,
                    None,
                    enrollment.failures,
                    None,
                );
            }
            self.event(uptime, "Enrollment window cancelled");
        }
    }

    /// `relay/R/command` from Politburo. A duplicate is ignored; anything not acted on is reported as refused.
    pub(crate) fn central_command(&mut self, payload: &[u8], uptime: u64, utc: Option<u64>) -> Result<()> {
        use central::{Command, CommandRefusal, CommandState};
        let command: central::RelayCommand = central::decode(payload).map_err(|_| Error::Malformed)?;
        if command.relay != self.id {
            return Err(Error::Target);
        }
        let request = command.request;
        let key = (request, command.op == Command::CancelPair);
        if self.displays.seen_commands.contains(&key) {
            return Ok(());
        }
        if self.displays.seen_commands.len() >= SEEN_COMMANDS {
            self.displays.seen_commands.pop_front();
        }
        self.displays.seen_commands.push_back(key);
        let refuse = |r: &mut Self, reason| {
            r.event(uptime, "Politburo pairing command refused");
            r.command_report(request, CommandState::Refused, Some(reason), 0, None);
            Ok(())
        };
        let Some(now_ms) = utc.map(|s| s.saturating_mul(1000)) else {
            return refuse(self, CommandRefusal::NoClock);
        };
        if now_ms > command.expires_ms {
            return refuse(self, CommandRefusal::Expired);
        }
        match command.op {
            Command::Pair { code } => {
                if self.enrolling(uptime).is_some() {
                    return refuse(self, CommandRefusal::Busy);
                }
                match self.open_enrollment(code.as_str(), uptime) {
                    Ok(_) => {
                        if let Some(enrollment) = self.displays.enrollment.as_mut() {
                            enrollment.request = Some(request);
                        }
                        self.command_report(request, CommandState::Opened, None, 0, None);
                        Ok(())
                    }
                    Err(Error::Busy) => refuse(self, CommandRefusal::Full),
                    Err(Error::Storage) => refuse(self, CommandRefusal::Locked),
                    Err(error) => Err(error),
                }
            }
            Command::CancelPair => {
                if self
                    .displays
                    .enrollment
                    .as_ref()
                    .is_some_and(|e| e.request == Some(request))
                {
                    self.cancel_enrollment(uptime);
                }
                Ok(())
            }
        }
    }

    fn command_report(
        &mut self,
        request: u64,
        state: central::CommandState,
        reason: Option<central::CommandRefusal>,
        failures: u8,
        display: Option<DeviceId>,
    ) {
        if self.displays.command_reports.len() >= MAX_COMMAND_REPORTS {
            self.displays.command_reports.remove(0);
        }
        self.displays.command_reports.push(central::CommandReport {
            v: central::VERSION,
            relay: self.id,
            request,
            observed_ms: None,
            state,
            reason,
            failures,
            display,
        });
    }

    /// `relay/R/command/reported` payloads to publish, stamped with the current time if the relay knows it.
    pub fn take_command_reports(&mut self, utc_ms: Option<u64>) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.displays.command_reports)
            .into_iter()
            .filter_map(|mut report| {
                report.observed_ms = utc_ms;
                central::encode(&report).ok()
            })
            .collect()
    }

    fn open_enrollment(&mut self, code: &str, uptime: u64) -> Result<u64> {
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Settings);
        }
        if self.displays.locked {
            return Err(Error::Storage);
        }
        if self.displays.list.len() >= MAX_DISPLAYS {
            return Err(Error::Busy);
        }
        let passkey = code.parse().map_err(|_| Error::Settings)?;
        // A code typed locally replaces a window Politburo opened.
        if self.enrolling(uptime).is_some() {
            self.cancel_enrollment(uptime);
        }
        self.displays.enrollment = Some(Enrollment {
            passkey,
            until: uptime + ENROLL_WINDOW_S,
            paired: None,
            failures: 0,
            request: None,
        });
        self.event(uptime, "Enrollment window opened");
        Ok(ENROLL_WINDOW_S)
    }

    fn known(&self, address: Address) -> Option<usize> {
        self.displays.list.iter().position(|d| d.address == address)
    }

    /// Whether a newly connected peer may stay: an associated display, or anyone while a window is open.
    pub fn ble_peer_allowed(&mut self, address: Address, uptime: u64) -> bool {
        self.known(address).is_some() || self.enrolling(uptime).is_some()
    }

    /// Record the result of a new pairing, as opposed to encryption restored from an existing bond. Only a pairing
    /// inside the enrollment window counts; a reset display may pair again under an address the relay already knows.
    pub fn ble_paired(&mut self, address: Address, success: bool, uptime: u64) {
        if self.enrolling(uptime).is_none() {
            return;
        }
        let Some(enrollment) = self.displays.enrollment.as_mut() else {
            return;
        };
        if success {
            enrollment.paired = Some(address);
            self.event(uptime, "Display paired, waiting for its introduction");
        } else {
            enrollment.failures += 1;
            let closed = enrollment.failures >= MAX_PAIRING_FAILURES;
            let (request, failures) = (enrollment.request, enrollment.failures);
            if closed {
                self.displays.enrollment = None;
            }
            if let Some(request) = request {
                let state = if closed {
                    central::CommandState::Closed
                } else {
                    central::CommandState::Failed
                };
                self.command_report(request, state, None, failures, None);
            }
            self.event(
                uptime,
                if closed {
                    "Enrollment closed after failed pairings"
                } else {
                    "Pairing failed"
                },
            );
        }
    }

    /// Bonds whose peers this relay no longer knows. The BLE layer deletes them.
    pub fn take_forgotten(&mut self) -> Vec<Address> {
        std::mem::take(&mut self.displays.forget)
    }

    /// Whether a bond belongs to an association or the current enrollment. While the record is unreadable every bond
    /// is kept, so a storage fault never unpairs displays.
    pub fn bond_wanted(&self, address: Address) -> bool {
        self.displays.locked
            || self.known(address).is_some()
            || self
                .displays
                .enrollment
                .as_ref()
                .is_some_and(|e| e.paired == Some(address))
    }

    /// One exchange on the link: decode a request from an encrypted, authenticated peer and answer it.
    pub fn ble_exchange(
        &mut self,
        address: Address,
        secure: bool,
        rssi_dbm: Option<i8>,
        request: &[u8],
        uptime: u64,
        utc_ms: Option<u64>,
    ) -> (Vec<u8>, LinkOutcome) {
        if !secure {
            return (reply(LinkResponse::Rejected(Reject::Unknown)), LinkOutcome::Continue);
        }
        let paired_now = self.enrolling(uptime).is_some()
            && self
                .displays
                .enrollment
                .as_ref()
                .is_some_and(|e| e.paired == Some(address));
        let recorded_bond = self.known(address).and_then(|i| self.displays.list[i].bond_fingerprint);
        let current_bond = self.store.display_bond(address);
        if !paired_now && (recorded_bond.is_none() || recorded_bond != current_bond) {
            return (reply(LinkResponse::Rejected(Reject::Unknown)), LinkOutcome::Continue);
        }
        match link::decode_request(request) {
            Ok(LinkRequest::Hello(hello)) => {
                let new_bond = if paired_now {
                    let Some(bond) = current_bond else {
                        return (reply(LinkResponse::Rejected(Reject::Busy)), LinkOutcome::Continue);
                    };
                    Some(bond)
                } else {
                    None
                };
                let (response, outcome) = self.hello(address, rssi_dbm, hello, uptime, utc_ms, new_bond);
                (reply(response), outcome)
            }
            Ok(_) if paired_now => (reply(LinkResponse::Rejected(Reject::Malformed)), LinkOutcome::Continue),
            Ok(other) => {
                let response = self.transfer(address, other, uptime);
                let outcome = if std::mem::take(&mut self.displays.firmware_waited) {
                    LinkOutcome::FirmwareWaits
                } else {
                    LinkOutcome::Continue
                };
                (response, outcome)
            }
            Err(hopaganda_proto::Error::UnsupportedVersion) => (
                reply(LinkResponse::Rejected(Reject::Unsupported)),
                LinkOutcome::Continue,
            ),
            Err(_) => (reply(LinkResponse::Rejected(Reject::Malformed)), LinkOutcome::Continue),
        }
    }

    /// The default content every display should show now, and its revision for the link (at least 1).
    pub fn render_input(&self) -> (RenderInput, u64) {
        let input = match &self.state.directive {
            Operation::RemoveOverride => Operation::PlainText(self.welcome_text().into()),
            other => other.clone(),
        };
        (input, self.state.revision.max(1))
    }

    /// The kinds of panel among the displays, in their order. The page previews the first one; without displays that
    /// is the E1002.
    fn panels(&self) -> Vec<Profile> {
        let mut panels = Vec::new();
        for panel in self.displays.list.iter().filter_map(Association::panel) {
            if !panels.contains(&panel) {
                panels.push(panel);
            }
        }
        if panels.is_empty() {
            panels.push(Profile::e1002());
        }
        panels
    }

    /// The kind of panel for which to call [`preview`](Self::preview_rendered) content rendered.
    pub fn preview_panel(&self) -> Profile {
        self.panels().first().copied().unwrap_or(Profile::e1002())
    }

    /// The next kind of panel for which no rendering of the current content is held.
    pub fn rendering_due(&self) -> Option<Profile> {
        self.panels()
            .into_iter()
            .find(|panel| self.current_rendering_for(*panel).is_none())
    }

    /// Keep a rendering of the current content, or why it failed. A result for older content is dropped.
    pub fn set_rendering(
        &mut self,
        input: RenderInput,
        rendering: std::result::Result<Rendering, String>,
        uptime: u64,
    ) {
        let (current, revision) = self.render_input();
        match rendering {
            Ok(r) if r.input == current && r.revision == revision => {
                let panels = self.panels();
                let list = &mut self.displays.renderings;
                list.retain(|held| {
                    held.input == current
                        && held.revision == revision
                        && held.panel != r.panel
                        && panels.contains(&held.panel)
                });
                list.push(r);
                self.displays.failure = None;
                self.event(uptime, format!("Content revision {revision} drawn for the displays"));
            }
            Ok(_) => {}
            Err(message) if input == current => {
                self.displays.renderings.clear();
                let event = format!("Content revision {revision} cannot be drawn: {message}");
                self.displays.failure = Some((input, revision, message));
                self.event(uptime, event);
            }
            Err(_) => {}
        }
    }

    /// State of the rendering for the current content, for the page.
    pub(crate) fn rendering_json(&self) -> Value {
        let (input, revision) = self.render_input();
        if let Some(r) = self.current_rendering() {
            return json!({"state": "ready", "revision": revision, "bytes": r.stream.len(), "warnings": r.warnings});
        }
        match &self.displays.failure {
            Some((i, rev, message)) if *i == input && *rev == revision => {
                json!({"state": "failed", "revision": revision, "error": message})
            }
            _ => json!({"state": "pending", "revision": revision}),
        }
    }

    /// Keep a page preview and describe it: `ready` with size and warnings, or `failed` with the reason in words.
    pub fn preview_rendered(&mut self, result: std::result::Result<Rendering, String>) -> crate::Response {
        let body = match result {
            Ok(rendering) => {
                let body = json!({"state": "ready", "bytes": rendering.stream.len(), "warnings": rendering.warnings});
                self.displays.preview = Some(rendering);
                body
            }
            Err(message) => {
                self.displays.preview = None;
                json!({"state": "failed", "error": message})
            }
        };
        crate::Response {
            status: 200,
            body: body.to_string().into_bytes(),
            action: crate::Action::None,
        }
    }

    pub(crate) fn preview_stream(&self) -> Option<&[u8]> {
        self.displays.preview.as_ref().map(|r| r.stream.as_slice())
    }

    /// The rendering of the current content the page shows, if it is ready.
    pub(crate) fn current_rendering(&self) -> Option<&Rendering> {
        self.current_rendering_for(self.preview_panel())
    }

    fn current_rendering_for(&self, panel: Profile) -> Option<&Rendering> {
        let (input, revision) = self.render_input();
        let mut held = self.displays.renderings.iter();
        held.find(|r| r.panel == panel && r.input == input && r.revision == revision)
    }

    /// The rendering of the current content for this display, if it is ready.
    fn rendering_for(&self, display: &Association) -> Option<&Rendering> {
        self.current_rendering_for(display.panel()?)
    }

    /// `Sync`, `Fetch`, `Stored`, `Firmware` and `FirmwareFetch` from an associated display.
    fn transfer(&mut self, address: Address, request: LinkRequest<'_>, uptime: u64) -> Vec<u8> {
        let Some(index) = self.known(address) else {
            return reply(LinkResponse::Rejected(Reject::Unknown));
        };
        let association = self.displays.list[index].clone();
        let id = association.id.clone();
        let Some(seen) = self.displays.seen.get(&id).cloned() else {
            // Sync, Fetch and Stored follow a Hello on the same connection.
            return reply(LinkResponse::Rejected(Reject::Malformed));
        };
        // A display awaiting central approval looks freshly paired: nothing to fetch.
        let approved = self.display_approved(&id);
        let offer = self
            .rendering_for(&association)
            .filter(|_| approved)
            .map(|r| FrameOffer {
                revision: r.revision,
                fingerprint: r.fingerprint,
                format: r.panel.format.id(),
                width: r.panel.width,
                height: r.panel.height,
                bytes: r.stream.len() as u32,
            });
        match request {
            LinkRequest::Sync => {
                let Some(offer) = offer else {
                    return reply(LinkResponse::Current);
                };
                let held = seen
                    .stored
                    .is_some_and(|s| s.fingerprint == offer.fingerprint && s.revision == offer.revision);
                if held {
                    return reply(LinkResponse::Current);
                }
                if let Some(s) = self.displays.seen.get_mut(&id) {
                    s.offered = Some(offer.fingerprint);
                }
                reply(LinkResponse::Offer(offer))
            }
            LinkRequest::Fetch { revision, offset } => {
                let valid = offer.is_some_and(|o| o.revision == revision && seen.offered == Some(o.fingerprint));
                let rendering = self.rendering_for(&association);
                let stream = rendering.map(|r| r.stream.as_slice()).filter(|_| valid);
                let Some(stream) = stream else {
                    return reply(LinkResponse::Rejected(Reject::Stale));
                };
                let start = offset as usize;
                if start >= stream.len() {
                    return reply(LinkResponse::Rejected(Reject::Malformed));
                }
                let end = stream.len().min(start + MAX_CHUNK_BYTES);
                reply(LinkResponse::Chunk {
                    offset,
                    data: &stream[start..end],
                })
            }
            LinkRequest::Stored(state) => {
                let current = offer.is_some_and(|o| o.fingerprint == state.fingerprint);
                if let Some(s) = self.displays.seen.get_mut(&id) {
                    s.stored = Some(state);
                    if current {
                        s.transferred = Some(state.revision);
                    }
                }
                self.displays.status_pending.insert(id.clone());
                let label = self.display_label(&id);
                self.event(
                    uptime,
                    format!("Display {label} stored content revision {}", state.revision),
                );
                reply(LinkResponse::Ack)
            }
            LinkRequest::PowerTimes(times) => {
                if let Some(s) = self.displays.seen.get_mut(&id) {
                    s.power_times = times;
                }
                self.displays.status_pending.insert(id);
                reply(LinkResponse::Ack)
            }
            LinkRequest::Firmware => {
                if self.firmware_for(&association, &seen).is_some() && self.firmware_busy(&id, uptime) {
                    // The display asks again at its next check-in.
                    let label = self.display_label(&id);
                    self.event(
                        uptime,
                        format!("Display {label} waits for firmware: another one is being updated"),
                    );
                    self.displays.firmware_waited = true;
                    return reply(LinkResponse::Current);
                }
                match self.firmware_for(&association, &seen) {
                    Some((package, force)) => reply(LinkResponse::Firmware(FirmwareOffer {
                        version: &package.version,
                        bytes: package.bytes().len() as u32,
                        digest: package.digest,
                        // Displays that report no build cannot read the offer that carries one.
                        build: package.build.filter(|_| seen.build.is_some()),
                        force,
                    })),
                    None => reply(LinkResponse::Current),
                }
            }
            LinkRequest::FirmwareFetch { digest, offset } => {
                let Some((package, _)) = self
                    .firmware_for(&association, &seen)
                    .filter(|(p, _)| p.digest == digest)
                else {
                    return reply(LinkResponse::Rejected(Reject::Stale));
                };
                let (held, version, build) = (package.bytes.clone(), package.version.clone(), package.build);
                let bytes = (*held).as_ref();
                let start = offset as usize;
                if start >= bytes.len() {
                    return reply(LinkResponse::Rejected(Reject::Malformed));
                }
                let end = bytes.len().min(start + MAX_CHUNK_BYTES);
                // A transfer that stalled past its slot while another display took it waits its turn.
                if self.firmware_busy(&id, uptime) {
                    return reply(LinkResponse::Rejected(Reject::Busy));
                }
                // The last chunk frees the slot; a transfer left unfinished frees it by timing out.
                if end == bytes.len() {
                    self.displays.firmware_slot = None;
                }
                let update = self.displays.updates.entry(id).or_insert_with(|| Update {
                    version: version.clone(),
                    build,
                    digest,
                    done: 0,
                    total: bytes.len() as u32,
                    began_s: uptime,
                    last_s: uptime,
                    installed: false,
                });
                if update.digest != digest || update.installed {
                    *update = Update {
                        version,
                        build,
                        digest,
                        done: 0,
                        total: bytes.len() as u32,
                        began_s: uptime,
                        last_s: uptime,
                        installed: false,
                    };
                }
                if offset == 0 {
                    update.began_s = uptime;
                }
                update.done = update.done.max(end as u32);
                update.last_s = uptime;
                reply(LinkResponse::Chunk {
                    offset,
                    data: &bytes[start..end],
                })
            }
            LinkRequest::Settings => {
                if approved
                    && Features(association.features).has(Features::SETTINGS)
                    && let Some((record, _)) = self.settings_for(&association)
                {
                    reply(LinkResponse::Settings(&record))
                } else {
                    reply(LinkResponse::Rejected(Reject::Unsupported))
                }
            }
            LinkRequest::Hello(_) => reply(LinkResponse::Rejected(Reject::Malformed)),
        }
    }

    /// Whether a display is in a firmware transfer: one fetched a chunk or took an offer within the slot's hold time.
    pub(crate) fn firmware_transfer_active(&self, uptime: u64) -> bool {
        self.displays
            .firmware_slot
            .as_ref()
            .is_some_and(|(_, last)| uptime.saturating_sub(*last) < FIRMWARE_SLOT_S)
    }

    /// Whether another display holds the firmware transfer slot. Otherwise `id` takes it.
    fn firmware_busy(&mut self, id: &str, uptime: u64) -> bool {
        if let Some((holder, last)) = &self.displays.firmware_slot
            && holder != id
            && uptime.saturating_sub(*last) < FIRMWARE_SLOT_S
        {
            return true;
        }
        self.displays.firmware_slot = Some((id.to_string(), uptime));
        false
    }

    /// The package this display may take, and whether the offer is forced. Offering is switched on, the model matches
    /// and the package is newer than what the display runs. With force on, a display that reports its build also gets
    /// any package of another build. The display applies the same rules before it takes anything.
    fn firmware_for(&self, display: &Association, seen: &Seen) -> Option<(&Package, bool)> {
        let settings = &self.state.settings;
        // While managed, Politburo's package is offered to approved displays; local offer switches do not apply.
        let managed = self.managed();
        let offered = |p: &&Package| {
            if managed {
                p.url == self.package_label()
            } else {
                settings.display_firmware_offer
            }
        };
        let package = self
            .displays
            .package
            .as_ref()
            .filter(|p| offered(p) && hopaganda_proto::firmware::fits(&p.model, &display.model))?;
        let force = !managed && settings.display_firmware_force && package.build.is_some() && seen.build.is_some();
        if force && package.build != seen.build {
            return Some((package, true));
        }
        let newer = crate::ota_allowed(&display.firmware, &package.version)
            && !crate::ota_allowed(&package.version, &display.firmware);
        // The same build is never offered, forced or not.
        let other = package.build.is_none() || package.build != seen.build;
        // A display without the managed feature cannot lock its settings: while managed it gets Politburo's package
        // even as another build of its own version, forced, which it takes only when the builds differ. Never an
        // older version.
        let unmanageable = managed
            && !Features(display.features).has(Features::MANAGED)
            && package.build.is_some()
            && seen.build.is_some()
            && crate::ota_allowed(&display.firmware, &package.version);
        if !newer && other && unmanageable {
            return Some((package, true));
        }
        (newer && other).then_some((package, false))
    }

    /// Version and length of the held display firmware package, for console lines about a transfer.
    pub fn display_firmware_held(&self) -> Option<(String, u32)> {
        let package = self.displays.package.as_ref()?;
        Some((package.version.clone(), package.bytes().len() as u32))
    }

    /// The page asked to fetch the package again: no retry delay applies.
    pub fn display_firmware_refetch(&self) -> bool {
        self.displays.refetch
    }

    /// Where display firmware comes from, as pages and the console name it: the local URL while standalone,
    /// `politburo:` and the digest the accepted central settings name while managed. Empty for none.
    fn package_label(&self) -> String {
        if !self.managed() {
            return self.state.settings.display_firmware_url.clone();
        }
        self.state
            .managed
            .as_ref()
            .and_then(|m| m.display_firmware)
            .map_or_else(String::new, |p| format!("politburo:{}", full_hex(&p.sha256.0)))
    }

    /// The package to fetch, by its label, when none from there is held or the page asked again.
    pub fn display_firmware_wanted(&self) -> Option<String> {
        let label = self.package_label();
        let held = self.displays.package.as_ref().is_some_and(|p| p.url == label);
        let refused = self.displays.no_package_room || self.displays.invalid.as_ref() == Some(&label);
        (!label.is_empty() && !refused && (self.displays.refetch || !held)).then_some(label)
    }

    /// Where to fetch the wanted package from.
    pub fn display_firmware_fetch(&self) -> Option<PackageSource> {
        let label = self.display_firmware_wanted()?;
        if !self.managed() {
            return Some(PackageSource::Url(label));
        }
        let package = self.state.managed.as_ref()?.display_firmware?;
        Some(PackageSource::Politburo {
            to: self.download_listener()?,
            sha256: package.sha256.0,
            bytes: package.bytes,
        })
    }

    /// The central display package and how far the relay has got with it, for `relay/R/status`.
    pub(crate) fn display_package_status(&self) -> Option<hopaganda_proto::managed::PackageStatus> {
        use hopaganda_proto::managed::PackageState;
        let package = self.state.managed.as_ref()?.display_firmware?;
        let label = self.package_label();
        let state = if self.displays.no_package_room {
            PackageState::NoRoom
        } else if self.displays.invalid.as_ref() == Some(&label) {
            PackageState::Invalid
        } else if self.displays.package.as_ref().is_some_and(|p| p.url == label) {
            PackageState::Ready
        } else {
            PackageState::Fetching
        };
        Some(hopaganda_proto::managed::PackageStatus {
            sha256: package.sha256,
            state,
        })
    }

    /// The relay's flash has no partition for display firmware: none is fetched or offered.
    pub fn set_no_package_room(&mut self) {
        self.displays.no_package_room = true;
    }

    /// Check a fetched package before it is written to flash. A refused one is recorded.
    /// RAM-only: the package fetch calls this from a thread whose stack is in PSRAM, which must never write flash.
    pub fn check_display_firmware(
        &mut self,
        url: &str,
        bytes: &[u8],
        digest: &[u8; 32],
        uptime: u64,
    ) -> std::result::Result<(), String> {
        match self.inspect_package(url, bytes, digest) {
            Ok(_) => Ok(()),
            Err(refusal) => Err(self.refuse_package(url, refusal, uptime)),
        }
    }

    /// Hold a package for displays, checked again. `fetched` tells a new one from one that was in flash when the relay
    /// started. Returns a description for the console. RAM-only, like [`Self::check_display_firmware`].
    pub fn install_display_firmware(
        &mut self,
        url: String,
        bytes: impl AsRef<[u8]> + Send + Sync + 'static,
        digest: [u8; 32],
        fetched: Option<u64>,
        uptime: u64,
    ) -> std::result::Result<String, String> {
        let contents = match self.inspect_package(&url, bytes.as_ref(), &digest) {
            Ok(contents) => contents,
            Err(refusal) => return Err(self.refuse_package(&url, refusal, uptime)),
        };
        let Contents {
            model,
            version,
            image_bytes,
            build,
        } = contents;
        let text = format!(
            "{model} firmware {version} build {}, {} bytes for a {image_bytes}-byte image",
            build.as_ref().map_or("unknown".into(), short_build),
            bytes.as_ref().len()
        );
        self.displays.package = Some(Package {
            url,
            bytes: Arc::new(bytes),
            digest,
            model,
            version,
            build,
            image_bytes,
            fetched_s: fetched,
        });
        self.displays.package_error = None;
        self.displays.refetch = false;
        let event = match fetched {
            Some(_) => "Display firmware fetched",
            None => "Display firmware loaded",
        };
        self.event(uptime, format!("{event}: {text}"));
        Ok(text)
    }

    /// Record a refusal, unless another source is wanted by now: that one is fetched next.
    fn refuse_package(&mut self, url: &str, refusal: Refusal, uptime: u64) -> String {
        if url == self.package_label() {
            if refusal.lasting {
                self.displays.invalid = Some(url.to_owned());
            }
            self.display_firmware_failed(refusal.message.clone(), uptime);
        }
        refusal.message
    }

    fn inspect_package(&self, url: &str, bytes: &[u8], digest: &[u8; 32]) -> std::result::Result<Contents, Refusal> {
        // The URL or the central package changed, or was cleared, while this fetch ran.
        if url != self.package_label() {
            return Err(Refusal {
                message: "the package source changed during the fetch; dropped".into(),
                lasting: false,
            });
        }
        let central = self
            .state
            .managed
            .as_ref()
            .and_then(|m| m.display_firmware)
            .filter(|_| self.managed());
        let refused = |message| Refusal {
            message,
            lasting: central.is_some(),
        };
        if let Some(p) = central
            && (bytes.len() as u64 != u64::from(p.bytes) || *digest != p.sha256.0)
        {
            return Err(refused(format!(
                "the file is {} bytes with SHA-256 {}, not the {} bytes and {} Politburo named",
                bytes.len(),
                short_build(digest),
                p.bytes,
                short_build(&p.sha256.0)
            )));
        }
        let header = Header::parse(bytes).map_err(|e| refused(format!("not a display firmware package ({e})")))?;
        if header.project != DISPLAY_PROJECT {
            return Err(refused(format!("{} is not display firmware", header.project)));
        }
        if header.package_bytes() != bytes.len() as u64 {
            return Err(refused(format!(
                "the package is {} bytes but its header describes {}",
                bytes.len(),
                header.package_bytes()
            )));
        }
        // The first block starts with the image header and application descriptor.
        let start = header.header_bytes as usize;
        let first = bytes
            .get(start..start + header.stream_bytes(0) as usize)
            .unwrap_or_default();
        let build = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(first, BLOCK_BYTES as usize)
            .ok()
            .and_then(|image| app_build(&image));
        Ok(Contents {
            model: header.model.to_string(),
            version: header.version.to_string(),
            image_bytes: header.image_bytes,
            build,
        })
    }

    /// A new URL drops the held package and fetches at once; an empty one only drops it.
    pub(crate) fn display_firmware_url_changed(&mut self) {
        self.drop_display_firmware();
        self.displays.refetch = !self.state.settings.display_firmware_url.is_empty();
    }

    /// Forget the held package before fetching another, which replaces it in flash. Transfers of it are refused as
    /// stale at their next chunk and free the slot for the new package.
    pub(crate) fn drop_display_firmware(&mut self) {
        self.displays.package = None;
        self.displays.package_error = None;
        self.displays.firmware_slot = None;
    }

    /// RAM-only, like [`Self::check_display_firmware`].
    pub fn display_firmware_failed(&mut self, message: String, uptime: u64) {
        self.displays.refetch = false;
        self.event(uptime, format!("Display firmware not fetched: {message}"));
        self.displays.package_error = Some(message);
    }

    fn hello(
        &mut self,
        address: Address,
        rssi_dbm: Option<i8>,
        hello: Hello<'_>,
        uptime: u64,
        utc_ms: Option<u64>,
        new_bond: Option<Fingerprint>,
    ) -> (LinkResponse<'static>, LinkOutcome) {
        let relay = self.id;
        // Displays without network time take the relay's clock from the greeting answer, and those that show local
        // times its UTC offset. Without a time zone the relay takes that of its LoRa bridge, or is on UTC.
        let utc_offset_min = utc_ms
            .filter(|_| hello.features.has(Features::LOCAL_TIME))
            .map(|ms| self.offset_min(ms));
        let welcome = |status, settings| LinkResponse::Welcome {
            relay,
            status,
            utc_ms,
            utc_offset_min,
            settings,
        };
        let utc = utc_ms.map(|ms| ms / 1000);
        let id = hello.display.to_string();
        if let Some(bond_fingerprint) = new_bond {
            // A display that was reset and enrolled again replaces its old association and bond.
            let mut list = self.displays.list.clone();
            let replaced: Vec<Address> = list
                .iter()
                .filter(|d| d.id == id && d.address != address)
                .map(|d| d.address)
                .collect();
            list.retain(|d| d.id != id && d.address != address);
            let mut association = self.associate(&hello, address, None);
            association.enrolled_at = utc;
            association.bond_fingerprint = Some(bond_fingerprint);
            association.bond = Some(central::PairingMark(self.random_bytes()));
            let offer = self.settings_offer(&association);
            list.push(association);
            if self.commit_displays(list).is_err() {
                return (LinkResponse::Rejected(Reject::Busy), LinkOutcome::Continue);
            }
            self.displays.forget.extend(replaced);
            self.displays.seen.remove(&id);
            self.displays.requests.remove(&id);
            if let Some(enrollment) = self.displays.enrollment.take()
                && let Some(request) = enrollment.request
            {
                let display = hello.display;
                self.displays
                    .requests
                    .retain(|id, _| self.displays.list.iter().any(|d| &d.id == id));
                self.displays.requests.insert(id.clone(), request);
                let state = central::CommandState::Enrolled;
                self.command_report(request, state, None, enrollment.failures, Some(display));
            }
            self.saw(&hello, rssi_dbm, uptime, utc);
            self.event(
                uptime,
                format!("Display {id} paired, {} {}", hello.model, hello.firmware),
            );
            return (welcome(link::Status::Enrolled, offer), LinkOutcome::Continue);
        }
        if let Some(index) = self.known(address) {
            if self.displays.list[index].id != id {
                self.event(uptime, format!("Display at {address} claimed to be {id}: refused"));
                return (LinkResponse::Rejected(Reject::Unknown), LinkOutcome::Continue);
            }
            self.saw(&hello, rssi_dbm, uptime, utc);
            if let Some(update) = self.displays.updates.get_mut(&id)
                && !update.installed
                && update.done == update.total
                && match (update.build, hello.build) {
                    (Some(sent), Some(running)) => sent == running,
                    _ => update.version == hello.firmware,
                }
            {
                update.installed = true;
                let version = update.version.clone();
                let label = self.display_label(&id);
                self.event(uptime, format!("Display {label} now runs firmware {version}"));
            }
            if self.displays.list[index].removing {
                let label = self.display_label(&id);
                let mut list = self.displays.list.clone();
                list.remove(index);
                if self.commit_displays(list).is_err() {
                    return (LinkResponse::Rejected(Reject::Busy), LinkOutcome::Continue);
                }
                self.displays.seen.remove(&id);
                self.event(uptime, format!("Display {label} removed"));
                return (
                    welcome(link::Status::Removed, None),
                    LinkOutcome::ForgetOnDisconnect(address),
                );
            }
            let mut updated = self.associate(&hello, address, Some(&self.displays.list[index]));
            let offer = self.settings_offer(&updated);
            // Requests go out once; a display that misses this answer does not get them again.
            let (reset, maintenance) = (updated.reset_local, updated.maintenance);
            updated.reset_local = false;
            updated.maintenance = false;
            if updated != self.displays.list[index] {
                let capabilities = {
                    let mut before = self.displays.list[index].clone();
                    before.reset_local = false;
                    before.maintenance = false;
                    before != updated
                };
                let mut list = self.displays.list.clone();
                list[index] = updated;
                // Capabilities are refreshed later if this write fails. A request that cannot be cleared is not
                // sent, so it is not repeated at every check-in.
                match self.commit_displays(list) {
                    Ok(()) => {
                        let label = self.display_label(&id);
                        if capabilities {
                            self.event(uptime, format!("Display {label} has new capabilities or firmware"));
                        }
                        if reset {
                            self.event(uptime, format!("Display {label} told to drop its own settings"));
                        }
                        if maintenance {
                            self.event(uptime, format!("Display {label} told to enter maintenance"));
                        }
                    }
                    Err(_) => {
                        return (
                            welcome(
                                link::Status::Known,
                                offer.map(|o| SettingsOffer {
                                    reset_local: false,
                                    maintenance: false,
                                    ..o
                                }),
                            ),
                            LinkOutcome::Continue,
                        );
                    }
                }
            }
            return (welcome(link::Status::Known, offer), LinkOutcome::Continue);
        }
        (LinkResponse::Rejected(Reject::Unknown), LinkOutcome::Continue)
    }

    fn associate(&self, hello: &Hello<'_>, address: Address, previous: Option<&Association>) -> Association {
        Association {
            id: hello.display.to_string(),
            address,
            bond_fingerprint: previous.and_then(|p| p.bond_fingerprint),
            bond: previous.and_then(|p| p.bond),
            model: hello.model.into(),
            firmware: hello.firmware.into(),
            width: hello.width,
            height: hello.height,
            format: hello.format,
            features: hello.features.0,
            enrolled_at: previous.and_then(|p| p.enrolled_at),
            removing: false,
            name: previous.map(|p| p.name.clone()).unwrap_or_default(),
            reset_local: previous.is_some_and(|p| p.reset_local),
            maintenance: previous.is_some_and(|p| p.maintenance),
        }
    }

    /// The display's entry in the accepted central list while the relay is managed.
    fn approved_display(&self, display: &Association) -> Option<&hopaganda_proto::managed::ApprovedDisplay> {
        let m = self.state.managed.as_ref().filter(|_| self.managed())?;
        m.approved
            .iter()
            .find(|a| a.display.to_string() == display.id && a.bond == display.bond)
    }

    /// The name of the display bound at `address`: its central name while managed, else the local one.
    pub fn display_name(&self, address: Address) -> Option<String> {
        let display = &self.displays.list[self.known(address)?];
        let name = self.approved_display(display).map_or(&display.name, |a| &a.name);
        (!name.is_empty()).then(|| name.clone())
    }

    /// Bound displays Politburo has not approved, as pairing requests. Displays being removed are left out.
    pub(crate) fn pending_pairings(&self) -> Vec<hopaganda_proto::managed::PairingRequest> {
        if !self.managed() {
            return Vec::new();
        }
        self.displays
            .list
            .iter()
            .filter(|d| !d.removing && d.bond_fingerprint.is_some() && self.approved_display(d).is_none())
            .filter_map(|d| {
                Some(hopaganda_proto::managed::PairingRequest {
                    display: d.id.parse().ok()?,
                    bond: d.bond,
                    model: d.model.clone(),
                    firmware: d.firmware.clone(),
                    build: None,
                    name: d.name.clone(),
                    request: self.displays.requests.get(&d.id).copied(),
                })
            })
            .collect()
    }

    /// Politburo rejected a pairing: remove it at the display's next check-in, as the BLE Remove does.
    pub(crate) fn reject_pairing(&mut self, id: &str, bond: Option<central::PairingMark>, uptime: u64) -> Result<()> {
        let Some(index) = self
            .displays
            .list
            .iter()
            .position(|d| d.id == id && d.bond == bond && !d.removing)
        else {
            return Ok(());
        };
        let mut list = self.displays.list.clone();
        list[index].removing = true;
        self.commit_displays(list)?;
        let label = self.display_label(id);
        self.event(uptime, format!("Display {label} rejected in Politburo: removing it"));
        Ok(())
    }

    /// Whether a display gets content and settings: every bound display while standalone, only centrally approved
    /// ones while managed.
    pub(crate) fn display_approved(&self, id: &str) -> bool {
        !self.managed()
            || self
                .displays
                .list
                .iter()
                .any(|d| d.id == id && self.approved_display(d).is_some())
    }

    /// Give bound displays their central names, so the page shows them. Best effort: settings records take the
    /// names from the central list in any case.
    pub(crate) fn name_displays(&mut self) {
        let mut list = self.displays.list.clone();
        for display in &mut list {
            if let Some(name) = self.approved_display(display).map(|a| a.name.clone()) {
                display.name = name;
            }
        }
        if list != self.displays.list {
            let _ = self.commit_displays(list);
        }
    }

    /// The settings record for one display, encoded, and its fingerprint: the display defaults with the display's
    /// name as hostname.
    fn settings_for(&self, display: &Association) -> Option<(Vec<u8>, [u8; 32])> {
        let mut record = self.state.settings.display.clone();
        let name = self
            .approved_display(display)
            .map_or(display.name.as_str(), |a| a.name.as_str());
        record.hostname = (!name.is_empty()).then(|| name.into());
        let bytes = record.encode().ok()?;
        let fingerprint = display_settings::fingerprint(&bytes);
        Some((bytes, fingerprint))
    }

    /// What `Welcome` says about settings: for displays that take them, the record to hold and the reset request.
    /// While managed, displays that announce the managed feature are told to drop and lock their local values.
    fn settings_offer(&self, display: &Association) -> Option<SettingsOffer> {
        let features = Features(display.features);
        if !features.has(Features::SETTINGS) || (self.managed() && self.approved_display(display).is_none()) {
            return None;
        }
        let (_, fingerprint) = self.settings_for(display)?;
        Some(SettingsOffer {
            fingerprint,
            reset_local: display.reset_local,
            maintenance: display.maintenance,
            managed: self.managed() && features.has(Features::MANAGED),
        })
    }

    /// The display status records the managed session publishes, retained, as display ID and record: those that
    /// changed since the last call, or with `all` (on every connect) every approved display seen since start.
    pub fn take_display_statuses(&mut self, all: bool) -> Vec<(String, Vec<u8>)> {
        let pending = std::mem::take(&mut self.displays.status_pending);
        if !self.managed() {
            return Vec::new();
        }
        let ids: Vec<String> = if all {
            self.displays.seen.keys().cloned().collect()
        } else {
            pending.into_iter().collect()
        };
        ids.into_iter()
            .filter_map(|id| {
                let record = self.display_status(&id)?;
                Some((id, record))
            })
            .collect()
    }

    /// `relay/R/display/D/status` for an approved display seen since start. Its frames count as central content
    /// only when they match the frame the relay offers for the central revision it holds; an older frame counts as
    /// none, and Politburo keeps the last confirmed one.
    /// This relay's own displays in the shape of [`Self::fleet_json`].
    pub(crate) fn fleet_displays(&self, uptime: u64) -> Vec<Value> {
        let show = |d: &Association| {
            let wanted = self.rendering_for(d).map(|r| r.fingerprint);
            let holds = |state: Option<FrameState>| wanted.zip(state).is_some_and(|(f, s)| s.fingerprint == f);
            let seen = self.displays.seen.get(&d.id);
            json!({
                "id":d.id,"name":d.name,"model":d.model,"firmware":d.firmware,"approved":self.display_approved(&d.id),
                "build":seen.and_then(|s| s.build.as_ref()).map(short_build),
                "seen":seen.map(|s| json!({
                    "ago_s":uptime.saturating_sub(s.uptime_s),"utc":s.utc,"rssi_dbm":s.rssi_dbm,
                    "battery_mv":s.battery_mv,"power":s.power.map(power_name),
                    "battery_since":s.power_times.battery_since,"full":s.power_times.full,
                    "stored_current":holds(s.stored),"applied_current":holds(s.applied),
                })),
            })
        };
        self.displays.list.iter().map(show).collect()
    }

    fn display_status(&self, id: &str) -> Option<Vec<u8>> {
        use hopaganda_proto::managed::{DisplayContent, DisplaySettingsState, DisplayStatus, Fingerprint};
        if !self.display_approved(id) {
            return None;
        }
        let display = self.displays.list.iter().find(|a| a.id == id)?;
        let seen = self.displays.seen.get(id)?;
        let central = |frame: Option<FrameState>| {
            let revision = self.state.managed.as_ref()?.content?;
            let offered = self.rendering_for(display)?;
            // The same picture may have come under another number, as after a new pairing. It is not drawn again.
            (frame?.fingerprint == offered.fingerprint).then_some(revision)
        };
        let status = DisplayStatus {
            v: hopaganda_proto::managed::VERSION,
            relay: self.id,
            display: id.parse().ok()?,
            observed_ms: seen.utc.map(|s| s * 1000),
            model: display.model.clone(),
            firmware: display.firmware.clone(),
            build: seen.build.map(|b| b[..4].iter().map(|x| format!("{x:02x}")).collect()),
            power: seen.power.map(Into::into),
            battery_mv: seen.battery_mv,
            battery_since_ms: seen.power_times.battery_since.map(|s| s.saturating_mul(1000)),
            full_ms: seen.power_times.full.map(|s| s.saturating_mul(1000)),
            rssi_dbm: seen.rssi_dbm,
            settings: DisplaySettingsState {
                offered: self.settings_offer(display).map(|o| Fingerprint(o.fingerprint)),
                held: seen.settings.and_then(|s| s.fingerprint).map(Fingerprint),
                local: seen.settings.map_or(0, |s| s.local),
                managed: Features(display.features).has(Features::MANAGED),
            },
            content: DisplayContent {
                stored: central(seen.stored),
                applied: central(seen.applied),
                error: None,
            },
        };
        hopaganda_proto::managed::encode(&status).ok()
    }

    fn saw(&mut self, hello: &Hello<'_>, rssi_dbm: Option<i8>, uptime: u64, utc: Option<u64>) {
        let id = hello.display.to_string();
        let before = self.displays.seen.get(&id);
        let transferred = before.and_then(|s| s.transferred);
        let mut power_times = before.map(|s| s.power_times).unwrap_or_default();
        if hello.power != Some(link::Power::Battery) {
            power_times.battery_since = None;
        }
        self.displays.status_pending.insert(id.clone());
        self.displays.seen.insert(
            id,
            Seen {
                uptime_s: uptime,
                utc,
                rssi_dbm,
                relay_rssi_dbm: hello.relay_rssi_dbm,
                build: hello.build,
                battery_mv: hello.battery_mv,
                power: hello.power,
                power_times,
                start: start_name(hello.start),
                stored: hello.stored,
                applied: hello.applied,
                offered: None,
                transferred,
                settings: hello.settings,
                address: hello.address,
            },
        );
    }

    /// How long after a check-in from maintenance its page link is shown: two of the display's check-in intervals and
    /// its jitter, as the display would use them. The display checks in again when it leaves maintenance, so this
    /// only covers a display that lost power or restarted there. A display that sets its own interval or power mode
    /// may use any interval, up to a day.
    fn maintenance_window(&self, seen: &Seen) -> u64 {
        let defaults = display_settings::DisplaySettings::defaults();
        let d = &self.state.settings.display;
        let local = seen.settings.map_or(0, |s| s.local);
        let own = [
            SettingsField::PowerMode,
            SettingsField::CheckinBatteryS,
            SettingsField::CheckinUsbS,
        ]
        .iter()
        .any(|f| local & f.bit() != 0);
        let interval = if own {
            *display_settings::CHECKIN_S.end()
        } else {
            let usb = match d.power_mode.unwrap_or_default() {
                display_settings::PowerMode::Usb => true,
                display_settings::PowerMode::Battery => false,
                display_settings::PowerMode::Auto => seen.power.is_some_and(link::Power::external),
            };
            let (field, default) = if usb {
                (d.checkin_usb_s, defaults.checkin_usb_s)
            } else {
                (d.checkin_battery_s, defaults.checkin_battery_s)
            };
            field.or(default).unwrap_or(60)
        };
        let jitter = d.checkin_jitter_s.or(defaults.checkin_jitter_s).unwrap_or(0);
        2 * u64::from(interval) + u64::from(jitter) + 60
    }

    pub(crate) fn displays_json(&mut self, uptime: u64) -> Value {
        let window = self.enrolling(uptime).and(self.displays.enrollment.as_ref());
        let displays: Vec<Value> = self
            .displays
            .list
            .iter()
            .map(|d| {
                let features = Features(d.features);
                let seen = self.displays.seen.get(&d.id);
                let wanted = self.rendering_for(d).map(|r| r.fingerprint);
                let holds = |state: Option<FrameState>| wanted.zip(state).map(|(f, s)| s.fingerprint == f);
                let settings = features.has(Features::SETTINGS).then(|| {
                    let wanted = self.settings_for(d).map(|(_, f)| f);
                    let state = seen.and_then(|s| s.settings);
                    let local: Vec<&str> = SettingsField::ALL
                        .into_iter()
                        .filter(|f| state.is_some_and(|s| s.local & f.bit() != 0))
                        .map(SettingsField::name)
                        .collect();
                    json!({
                        "reported": state.is_some(),
                        "current": state.is_some_and(|s| s.fingerprint.is_some() && s.fingerprint == wanted),
                        "local": local, "reset_pending": d.reset_local,
                    })
                });
                // The maintenance page, while the display last checked in from maintenance with an address.
                let maintenance = seen
                    .filter(|s| uptime.saturating_sub(s.uptime_s) <= self.maintenance_window(s))
                    .and_then(|s| {
                        let address = std::net::Ipv4Addr::from(s.address?);
                        Some(json!({"url": format!("http://{address}/"), "ago_s": uptime.saturating_sub(s.uptime_s)}))
                    });
                json!({
                    "id":d.id, "name":d.name, "settings":settings, "maintenance":maintenance,
                    "maintenance_requested":d.maintenance,
                    "address":d.address.to_string(), "model":d.model, "firmware":d.firmware,
                    "width":d.width, "height":d.height, "format":d.format,
                    "battery":features.has(Features::BATTERY), "buttons":features.has(Features::BUTTONS),
                    "enrolled_at":d.enrolled_at, "removing":d.removing, "approved":self.display_approved(&d.id),
                    "seen":self.displays.seen.get(&d.id).map(|s| json!({
                        "ago_s":uptime.saturating_sub(s.uptime_s), "utc":s.utc, "rssi_dbm":s.rssi_dbm,
                        "build":s.build.as_ref().map(|b| full_hex(b)),
                        "relay_rssi_dbm":s.relay_rssi_dbm,
                        "battery_mv":s.battery_mv, "power":s.power.map(power_name), "start":s.start,
                        "battery_since":s.power_times.battery_since, "full":s.power_times.full,
                        "stored":revision(s.stored),
                        "applied":revision(s.applied), "transferred":s.transferred,
                        "stored_current":holds(s.stored), "applied_current":holds(s.applied)
                    })),
                    "update":self.displays.updates.get(&d.id).map(|u| json!({
                        "version":u.version, "build":u.build.as_ref().map(|b| full_hex(b)), "done":u.done,
                        "total":u.total, "installed":u.installed,
                        "seconds":u.last_s.saturating_sub(u.began_s), "ago_s":uptime.saturating_sub(u.last_s),
                        "running":d.firmware,
                    })),
                })
            })
            .collect();
        json!({
            "enrollment": window.map(|e| json!({
                "seconds_left": e.until.saturating_sub(uptime), "paired": e.paired.is_some()
            })),
            "locked": self.displays.locked,
            "rendered": self.current_rendering().map(|r| json!({
                "revision": r.revision, "bytes": r.stream.len(), "fingerprint": r.fingerprint[..6].iter().map(|b| format!("{b:02x}")).collect::<String>()
            })),
            "limit": MAX_DISPLAYS,
            "displays": displays,
            "firmware": {
                "url": self.state.settings.display_firmware_url,
                "offer": self.state.settings.display_firmware_offer,
                "force": self.state.settings.display_firmware_force,
                "room": !self.displays.no_package_room,
                "error": self.displays.package_error,
                "pending": self.display_firmware_wanted().is_some() && self.displays.package_error.is_none(),
                "package": self.displays.package.as_ref().map(|p| json!({
                    "url": p.url, "model": p.model, "version": p.version, "bytes": p.bytes().len(),
                    "build": p.build.as_ref().map(|b| full_hex(b)),
                    "image_bytes": p.image_bytes, "ago_s": p.fetched_s.map(|at| uptime.saturating_sub(at)),
                })),
            },
        })
    }

    /// Admin routes under `displays`.
    pub(crate) fn display_route(&mut self, method: &str, path: &str, body: &[u8], uptime: u64) -> Result<(u16, Value)> {
        match (method, path) {
            ("GET", "") => Ok((200, self.displays_json(uptime))),
            ("POST", "enroll") => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Enroll {
                    code: String,
                }
                let request: Enroll = serde_json::from_slice(body)?;
                let seconds = self.open_enrollment(request.code.trim(), uptime)?;
                Ok((202, json!({"ok":true,"seconds":seconds})))
            }
            ("POST", "firmware/fetch") => {
                if self.state.settings.display_firmware_url.is_empty() {
                    return Err(Error::Settings);
                }
                self.drop_display_firmware();
                self.displays.refetch = true;
                Ok((202, json!({"ok":true})))
            }
            ("DELETE", "enroll") => {
                self.cancel_enrollment(uptime);
                Ok((200, json!({"ok":true})))
            }
            ("POST", "reset-settings") => {
                // Every display drops its local settings at its next check-in.
                let mut list = self.displays.list.clone();
                for d in &mut list {
                    d.reset_local = Features(d.features).has(Features::SETTINGS);
                }
                self.commit_displays(list)?;
                self.event(uptime, "Displays asked to drop local settings");
                Ok((200, json!({"ok":true})))
            }
            (method, rest)
                if rest.ends_with("/reset-settings") || rest.ends_with("/maintenance") || method == "PUT" =>
            {
                let (id, request) = rest.split_once('/').unwrap_or((rest, ""));
                id.parse::<DeviceId>().map_err(|_| Error::NotFound)?;
                let index = self
                    .displays
                    .list
                    .iter()
                    .position(|d| d.id == id)
                    .ok_or(Error::NotFound)?;
                let mut list = self.displays.list.clone();
                // Both requests travel with the settings offer, which only displays that take settings understand.
                let supported = Features(list[index].features).has(Features::SETTINGS);
                match (method, request) {
                    ("POST", "reset-settings") => {
                        if !supported {
                            return Err(Error::Unsupported);
                        }
                        list[index].reset_local = true;
                        self.commit_displays(list)?;
                        let label = self.display_label(id);
                        self.event(uptime, format!("Display {label} is to drop its own settings"));
                    }
                    ("POST" | "DELETE", "maintenance") => {
                        if !supported {
                            return Err(Error::Unsupported);
                        }
                        list[index].maintenance = method == "POST";
                        self.commit_displays(list)?;
                        self.event(
                            uptime,
                            if method == "POST" {
                                "Display asked to enter maintenance"
                            } else {
                                "Maintenance request withdrawn"
                            },
                        );
                    }
                    ("PUT", "") => {
                        #[derive(Deserialize)]
                        #[serde(deny_unknown_fields)]
                        struct Rename {
                            name: String,
                        }
                        let rename: Rename = serde_json::from_slice(body)?;
                        let name = rename.name.trim().to_owned();
                        if !display_settings::valid_hostname(&name) {
                            return Err(Error::Settings);
                        }
                        list[index].name = name;
                        self.commit_displays(list)?;
                        let label = self.display_label(id);
                        self.event(uptime, format!("Display renamed: {label}"));
                    }
                    _ => return Err(Error::NotFound),
                }
                Ok((200, json!({"ok":true})))
            }
            (method, rest) => {
                // DELETE marks a display for removal at its next check-in; POST …/forget drops it at once.
                let (id, force) = match (method, rest.strip_suffix("/forget")) {
                    ("POST", Some(id)) => (id, true),
                    ("DELETE", None) => (rest, false),
                    _ => return Err(Error::NotFound),
                };
                id.parse::<DeviceId>().map_err(|_| Error::NotFound)?;
                let index = self
                    .displays
                    .list
                    .iter()
                    .position(|d| d.id == id)
                    .ok_or(Error::NotFound)?;
                let mut list = self.displays.list.clone();
                let label = self.display_label(id);
                if force {
                    let removed = list.remove(index);
                    self.commit_displays(list)?;
                    self.displays.seen.remove(id);
                    self.displays.forget.push(removed.address);
                    self.event(uptime, format!("Display {label} forgotten"));
                } else {
                    list[index].removing = true;
                    self.commit_displays(list)?;
                    self.event(uptime, format!("Display {label} is removed at its next check-in"));
                }
                Ok((200, json!({"ok":true,"forgotten":force})))
            }
        }
    }
}

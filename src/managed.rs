// SPDX-License-Identifier: MIT
//! Managed mode: enrollment with Politburo and the managed part of the relay record
//! ([enrollment](https://github.com/sjm42/hopaganda-proto/blob/master/docs/enrollment.md),
//! [device HTTPS](https://github.com/sjm42/hopaganda-proto/blob/master/docs/device-api.md)). The device layer makes
//! the HTTPS requests and the MQTT test and reports each outcome here; this module keeps the state and decides what
//! comes next, so the whole sequence runs in host tests.
use crate::{Error, Relay, Result, Store, settings::Token};
use hopaganda_proto::managed::{
    self, ApprovedDisplay, CAPABILITY, Credentials, Decision, Downloads, EnrollmentReply, EnrollmentRequest, ErrorCode,
    ErrorReply, Fingerprint, FirmwarePackage, Import, MqttAccess, PENDING_EXPIRY_S, PackageState, PackageStatus,
    Secret, WifiProfile, WifiSource,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use hopaganda_proto::managed::Mode;

/// How often a pending enrollment asks whether the despot has decided.
pub const POLL_S: u64 = 5;
/// The topics under `relay/R/` a managed relay subscribes to.
pub const MANAGED_SUFFIXES: [&str; 4] = ["set", "config", "displays", "command"];
/// Retry delays after a failed request: exponential from 5 s to 5 min, with full jitter applied by the caller.
pub(crate) const RETRY_MIN_S: u64 = 5;
pub(crate) const RETRY_MAX_S: u64 = 300;

/// The managed part of the relay record. Absent while the relay has never been managed.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Managed {
    pub(crate) mode: Stored,
    /// Politburo's device listener: `https://host:port`. A remote relay has its bridge's, for downloads.
    pub(crate) url: String,
    /// SHA-256 of the device listener's certificate (DER), pinned at enrollment. Removed when the relay is
    /// decommissioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pin: Option<Fingerprint>,
    /// The device token and broker access. Removed when the relay is decommissioned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) credentials: Option<Credentials>,
    /// The central content revision the relay serves, from `relay/R/set`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) content: Option<u64>,
    /// The accepted settings revision, from `relay/R/config`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) settings: Option<Stream>,
    /// The accepted display list revision, from `relay/R/displays`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) displays: Option<Stream>,
    /// The approved displays and their names, from the accepted display list. Only these receive content and
    /// settings while the relay is managed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) approved: Vec<ApprovedDisplay>,
    /// Status interval from the accepted settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) heartbeat_s: Option<u32>,
    /// Telemetry interval from the accepted settings. Managed relays publish no telemetry topic yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) telemetry_s: Option<u32>,
    /// The display package and relay image the accepted settings name, fetched from Politburo by digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) display_firmware: Option<FirmwarePackage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) relay_firmware: Option<FirmwarePackage>,
    /// The relay image last installed from Politburo and what became of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) relay_image: Option<crate::image::Installed>,
    /// How a remote relay gets firmware, from the accepted settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) downloads: Option<Downloads>,
    /// Where the Wi-Fi profiles came from, as reported in `config/reported`.
    #[serde(default, skip_serializing_if = "is_central")]
    pub(crate) wifi: WifiSource,
    /// The last working profiles while a new set, central or a local override, is on trial: restored when the new set
    /// has not reached the broker within [`WIFI_TRIAL_S`] of starting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) wifi_previous: Option<Vec<WifiProfile>>,
    /// Where `wifi_previous` came from, while a local override is on trial.
    #[serde(default, skip_serializing_if = "is_central")]
    pub(crate) wifi_before: WifiSource,
    /// The last local override did not reach the broker and was undone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) wifi_failed: bool,
}

impl Managed {
    /// A relay newly managed, before any central record. `pin` and `credentials` are absent behind a LoRa bridge.
    pub(crate) fn new(url: String, pin: Option<Fingerprint>, credentials: Option<Credentials>) -> Self {
        Managed {
            mode: Stored::Managed,
            url,
            pin,
            credentials,
            content: None,
            settings: None,
            displays: None,
            approved: Vec::new(),
            heartbeat_s: None,
            telemetry_s: None,
            display_firmware: None,
            relay_firmware: None,
            relay_image: None,
            downloads: None,
            wifi: WifiSource::Central,
            wifi_previous: None,
            wifi_before: WifiSource::Central,
            wifi_failed: false,
        }
    }
}

fn is_central(source: &WifiSource) -> bool {
    *source == WifiSource::Central
}

/// How long a new Wi-Fi set has to reach the broker before the relay goes back to the last working set.
pub const WIFI_TRIAL_S: u64 = 600;

/// An accepted revision of a settings or display list stream and the SHA-256 of its exact bytes, to tell a retained
/// replay from a conflicting record at the same revision.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Stream {
    pub(crate) revision: u64,
    pub(crate) digest: Fingerprint,
}

/// The managed modes that persist. Managed offline is Managed without a broker session; Pending lives in RAM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stored {
    Managed,
    Revoked,
    Decommissioned,
}

/// Where an enrollment attempt stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Send the enrollment request.
    Requesting,
    /// The despot has not decided: ask again.
    Pending,
    /// Approved: collect the credentials.
    Approved,
    /// Credentials collected: connect to the broker with them.
    Testing(Box<Credentials>),
    /// The broker accepted them: confirm with the new device token.
    Confirming(Box<Credentials>),
    /// Ended without enrolling; the relay stays in its previous mode.
    Failed(String),
}

/// An enrollment in progress. In RAM only: a restart abandons it and leaves the previous mode.
pub struct Attempt {
    url: String,
    host: String,
    port: u16,
    code: String,
    session: Secret,
    /// The certificate seen first in this attempt. Every later request must present the same one.
    pin: Option<[u8; 32]>,
    step: Step,
    started_s: u64,
    /// When the attempt ended, for showing why only for a while.
    ended_s: u64,
    /// When the pending request or the collected credentials expire, from Politburo: Unix milliseconds.
    expires_ms: Option<u64>,
    failures: u32,
    /// Whether it has asked anything yet. An answer before that was for the attempt it replaced.
    asked: bool,
    /// Leave out the remote relays: a Politburo from before 2.1.0 refuses a request with them.
    alone: bool,
    /// Why the last request did not get through, while retrying.
    trouble: Option<String>,
}

/// The next request of an enrollment, for the device layer to make.
#[derive(Debug, PartialEq)]
pub enum Task {
    /// `POST /device/v1/enrollments` with `body`, no secret.
    Request { body: Vec<u8> },
    /// `GET /device/v1/enrollments/current` with the session secret.
    Poll,
    /// `POST /device/v1/enrollments/current/collect` with the session secret.
    Collect,
    /// Connect to the broker with these credentials, then disconnect.
    Test(Box<MqttAccess>),
    /// `POST /device/v1/enrollments/current/confirm` with the new device token.
    Confirm,
}

impl Task {
    /// The request's method and path, for HTTPS tasks.
    pub fn route(&self) -> Option<(&'static str, &'static str)> {
        match self {
            Task::Request { .. } => Some(("POST", "/device/v1/enrollments")),
            Task::Poll => Some(("GET", "/device/v1/enrollments/current")),
            Task::Collect => Some(("POST", "/device/v1/enrollments/current/collect")),
            Task::Confirm => Some(("POST", "/device/v1/enrollments/current/confirm")),
            Task::Test(_) => None,
        }
    }
}

/// What a task came to.
#[derive(Debug)]
pub enum Outcome {
    /// The device listener answered over TLS. `cert` is the SHA-256 of the certificate it presented.
    Answer {
        cert: [u8; 32],
        status: u16,
        body: Vec<u8>,
        retry_after_s: Option<u64>,
    },
    /// No answer: the connection, the handshake or the request failed. With `cert` when the handshake saw one.
    Unreachable { cert: Option<[u8; 32]>, reason: String },
    /// The broker test: connected, or why not.
    Broker(std::result::Result<(), String>),
}

/// The next task and how long to wait before it, or nothing when the attempt is over.
pub struct Next {
    pub task: Task,
    pub wait_s: u64,
    /// Where to send HTTPS tasks: host, port, the certificate to require (none until the first answer) and the
    /// secret for `Authorization: Bearer`.
    pub host: String,
    pub port: u16,
    pub pin: Option<[u8; 32]>,
    pub secret: Option<String>,
}

/// Parse a device listener URL: `https://host:port`, nothing after the port but an optional `/`.
pub(crate) fn device_url(text: &str) -> Result<(String, u16)> {
    let rest = text.strip_prefix("https://").ok_or(Error::Settings)?;
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = authority.rsplit_once(':').ok_or(Error::Settings)?;
    let port = port.parse::<u16>().map_err(|_| Error::Settings)?;
    if host.is_empty()
        || host.len() > 253
        || port == 0
        || !host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
    {
        return Err(Error::Settings);
    }
    Ok((host.to_ascii_lowercase(), port))
}

/// Unpadded base64url, as device secrets are written.
fn base64url(bytes: &[u8]) -> String {
    base64(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
        false,
    )
}

/// Base64 over `alphabet`, padded with `=` when `pad`.
pub(crate) fn base64(bytes: &[u8], alphabet: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(char::from(alphabet[(n >> (18 - 6 * i) & 63) as usize]));
        }
        if pad {
            out.push_str(&"=="[..3 - chunk.len()]);
        }
    }
    out
}

fn hex(bytes: &[u8; 32]) -> String {
    crate::backup::hex(bytes)
}

impl<S: Store> Relay<S> {
    /// The relay's mode as `relay/R/status` reports it, before the broker session is taken into account: a Managed
    /// relay without one is Managed offline.
    pub fn mode(&self) -> Mode {
        if self
            .attempt
            .as_ref()
            .is_some_and(|a| !matches!(a.step, Step::Failed(_)))
        {
            return Mode::Pending;
        }
        match self.state.managed.as_ref().map(|m| m.mode) {
            None => Mode::Standalone,
            Some(Stored::Managed) => Mode::Managed,
            Some(Stored::Revoked) => Mode::Revoked,
            Some(Stored::Decommissioned) => Mode::Decommissioned,
        }
    }

    /// Whether Politburo owns content and policy: local authoring and policy writes are refused.
    pub fn managed(&self) -> bool {
        matches!(
            self.state.managed.as_ref().map(|m| m.mode),
            Some(Stored::Managed | Stored::Revoked)
        )
    }

    /// The broker access of a managed relay.
    pub fn managed_broker(&self) -> Option<&MqttAccess> {
        let managed = self.state.managed.as_ref().filter(|_| self.managed())?;
        managed.credentials.as_ref().map(|c| &c.mqtt)
    }

    pub(crate) fn random_bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0; N];
        for chunk in out.chunks_mut(16) {
            let salt = self.store.salt();
            chunk.copy_from_slice(&salt[..chunk.len()]);
        }
        out
    }

    /// Start enrolling with the device listener at `url`. Replaces an attempt in progress.
    pub(crate) fn start_enrollment(&mut self, url: &str, uptime: u64) -> Result<()> {
        if self.managed() && self.mode() != Mode::Revoked {
            return Err(Error::Managed);
        }
        // A remote relay is enrolled through its bridge.
        if self.radio_bridge().is_some() {
            return Err(Error::Paired);
        }
        let (host, port) = device_url(url)?;
        // Six digits without modulo bias.
        let code = loop {
            let n = u32::from_le_bytes(self.random_bytes());
            if n < 4_294_000_000 {
                break format!("{:06}", n % 1_000_000);
            }
        };
        let session = Secret::new(base64url(&self.random_bytes::<32>())).map_err(|_| Error::Malformed)?;
        self.attempt = Some(Attempt {
            url: format!("https://{host}:{port}"),
            host,
            port,
            code,
            session,
            pin: None,
            step: Step::Requesting,
            started_s: uptime,
            ended_s: 0,
            expires_ms: None,
            failures: 0,
            asked: false,
            alone: false,
            trouble: None,
        });
        self.event(uptime, format!("Enrollment started with {url}"));
        Ok(())
    }

    /// The local values offered for import, with the request.
    pub(crate) fn import(&self) -> Import {
        let s = &self.state.settings;
        Import {
            displays: self.display_imports(),
            wifi: s.profiles.iter().map(|p| p.managed()).collect(),
            admin_token: match &s.admin_token {
                Token::Hash(hash) => Some(*hash),
                Token::Plain(_) => None,
            },
            display_admin_token: s.display.admin_token,
            time_zone: s.time_zone.clone(),
            hostname: s.hostname.clone(),
            ntp: s.ntp.clone(),
            oled_timeout_s: Some(s.oled_timeout),
        }
    }

    /// The next enrollment request, or `None` when no attempt is running. Ends an attempt that ran out of time.
    pub fn enrollment_next(&mut self, uptime: u64) -> Option<Next> {
        let attempt = self.attempt.as_ref()?;
        if matches!(attempt.step, Step::Failed(_)) {
            return None;
        }
        // Politburo forgets a pending request, and unconfirmed credentials, after 15 minutes.
        if uptime.saturating_sub(attempt.started_s) > 2 * PENDING_EXPIRY_S {
            self.fail_enrollment("expired", uptime);
            return None;
        }
        let task = match &attempt.step {
            Step::Requesting => {
                let request = EnrollmentRequest {
                    relay: self.id,
                    model: crate::MODEL.into(),
                    firmware: crate::VERSION.into(),
                    build: self.build.clone(),
                    capabilities: vec![CAPABILITY.into()],
                    code: attempt.code.clone(),
                    session: attempt.session.clone(),
                    import: self.import(),
                    remotes: if attempt.alone {
                        Vec::new()
                    } else {
                        self.remote_offers()
                    },
                };
                match managed::encode(&request) {
                    Ok(body) => Task::Request { body },
                    Err(_) => {
                        self.fail_enrollment("the relay's settings cannot be offered for import", uptime);
                        return None;
                    }
                }
            }
            Step::Pending => Task::Poll,
            Step::Approved => Task::Collect,
            Step::Testing(c) => Task::Test(Box::new(c.mqtt.clone())),
            Step::Confirming(_) => Task::Confirm,
            Step::Failed(_) => return None,
        };
        let attempt = self.attempt.as_mut()?;
        attempt.asked = true;
        let wait_s = match (&task, attempt.failures) {
            (_, 0) if attempt.step == Step::Pending => POLL_S,
            (_, 0) => 0,
            (_, n) => (RETRY_MIN_S << (n - 1).min(6)).min(RETRY_MAX_S),
        };
        let secret = match &attempt.step {
            Step::Pending | Step::Approved => Some(attempt.session.as_str().to_owned()),
            Step::Confirming(c) => Some(c.device_token.as_str().to_owned()),
            _ => None,
        };
        Some(Next {
            task,
            wait_s,
            host: attempt.host.clone(),
            port: attempt.port,
            pin: attempt.pin,
            secret,
        })
    }

    fn fail_enrollment(&mut self, reason: &str, uptime: u64) {
        if let Some(attempt) = self.attempt.as_mut() {
            attempt.step = Step::Failed(reason.into());
            attempt.trouble = None;
            attempt.ended_s = uptime;
        }
        self.event(uptime, format!("Enrollment with Politburo ended: {reason}"));
    }

    /// Record what the last task came to. A retry delay from the listener's `Retry-After` is returned.
    pub fn enrollment_outcome(&mut self, outcome: Outcome, uptime: u64) -> Option<u64> {
        let attempt = self.attempt.as_mut()?;
        if matches!(attempt.step, Step::Failed(_)) || !attempt.asked {
            return None;
        }
        // The first certificate is the candidate pin; any other one ends the attempt.
        let cert = match &outcome {
            Outcome::Answer { cert, .. } => Some(*cert),
            Outcome::Unreachable { cert, .. } => *cert,
            Outcome::Broker(_) => None,
        };
        if let Some(cert) = cert {
            match attempt.pin {
                None => attempt.pin = Some(cert),
                Some(pin) if pin != cert => {
                    self.fail_enrollment("the device certificate changed", uptime);
                    return None;
                }
                Some(_) => {}
            }
        }
        let (status, body, retry_after_s) = match outcome {
            Outcome::Answer {
                status,
                body,
                retry_after_s,
                ..
            } => (status, body, retry_after_s),
            Outcome::Unreachable { reason, .. } => {
                attempt.failures += 1;
                attempt.trouble = Some(reason);
                return None;
            }
            Outcome::Broker(Ok(())) => {
                if let Step::Testing(c) = &attempt.step {
                    attempt.step = Step::Confirming(c.clone());
                }
                attempt.failures = 0;
                attempt.trouble = None;
                return None;
            }
            Outcome::Broker(Err(reason)) => {
                attempt.failures += 1;
                attempt.trouble = Some(format!("broker: {reason}"));
                return None;
            }
        };
        let step = attempt.step.clone();
        let error = (status >= 400)
            .then(|| managed::decode::<ErrorReply>(&body).ok().map(|e| e.error))
            .flatten();
        // Retry what the listener could not answer now; the contract's codes decide the rest.
        if matches!(error, Some(ErrorCode::RateLimited | ErrorCode::Unavailable)) || status >= 500 {
            attempt.failures += 1;
            attempt.trouble = Some(format!("Politburo answered {status}"));
            return retry_after_s;
        }
        attempt.failures = 0;
        attempt.trouble = None;
        match (step, status) {
            // An approved collect carries the credentials; otherwise it answers like a poll.
            (Step::Approved, 200) => return self.collected(&body, uptime),
            (Step::Requesting | Step::Pending | Step::Approved, 200 | 202) => {
                let Ok(reply) = managed::decode::<EnrollmentReply>(&body) else {
                    self.fail_enrollment("unexpected answer", uptime);
                    return None;
                };
                let attempt = self.attempt.as_mut()?;
                attempt.expires_ms = reply.expires_ms;
                match reply.state {
                    Decision::Pending => attempt.step = Step::Pending,
                    Decision::Approved => attempt.step = Step::Approved,
                    Decision::Rejected => self.fail_enrollment("rejected by the despot", uptime),
                }
            }
            (Step::Confirming(credentials), 204) => self.commit_enrollment(*credentials, uptime),
            // They are enrolled one by one later then, as after a new pairing.
            (Step::Requesting, _)
                if matches!(error, Some(ErrorCode::Invalid | ErrorCode::TooLarge))
                    && !attempt.alone
                    && self.remotes.any() =>
            {
                attempt.alone = true;
            }
            (_, _) => {
                let reason = match error {
                    Some(ErrorCode::EnrollmentClosed) => "enrollment is closed in Politburo",
                    Some(ErrorCode::AlreadyActive) => "this relay is already enrolled",
                    Some(ErrorCode::Rejected) => "rejected by the despot",
                    Some(ErrorCode::Unauthorized | ErrorCode::NotFound) => "expired",
                    Some(ErrorCode::Invalid) => "refused as invalid",
                    _ => "unexpected answer",
                };
                self.fail_enrollment(reason, uptime);
            }
        }
        None
    }

    fn collected(&mut self, body: &[u8], uptime: u64) -> Option<u64> {
        match managed::decode::<Credentials>(body) {
            Ok(credentials) if credentials.relay == self.id => {
                if let Some(attempt) = self.attempt.as_mut() {
                    attempt.step = Step::Testing(Box::new(credentials));
                }
            }
            _ => self.fail_enrollment("the credentials are not for this relay", uptime),
        }
        None
    }

    fn commit_enrollment(&mut self, credentials: Credentials, uptime: u64) {
        let Some(attempt) = self.attempt.as_ref() else {
            return;
        };
        let Some(pin) = attempt.pin else {
            self.fail_enrollment("no certificate to pin", uptime);
            return;
        };
        let mut next = self.state.clone();
        let event = format!("Managed by Politburo at {}", attempt.url);
        next.managed = Some(Managed::new(
            attempt.url.clone(),
            Some(Fingerprint(pin)),
            Some(credentials),
        ));
        match self.commit(next) {
            Ok(()) => {
                self.attempt = None;
                self.event(uptime, event);
            }
            Err(_) => self.fail_enrollment("the managed record could not be stored", uptime),
        }
    }

    /// Leave managed mode locally: credentials and pin go, cached content, displays and bonds stay. A relay managed
    /// through a LoRa bridge also ends that pairing, or the bridge would bring it back.
    pub(crate) fn decommission(&mut self, uptime: u64) -> Result<()> {
        if !self.managed() {
            return Err(Error::NotFound);
        }
        match self.radio_bridge().filter(|_| self.via_bridge()) {
            Some(bridge) => self.remove_radio_link(bridge.peer.parse().map_err(|_| Error::Settings)?, uptime),
            None => self.end_management(uptime),
        }
    }

    pub(crate) fn end_management(&mut self, uptime: u64) -> Result<()> {
        let mut next = self.state.clone();
        if let Some(managed) = next.managed.as_mut() {
            managed.mode = Stored::Decommissioned;
            managed.pin = None;
            managed.credentials = None;
            managed.downloads = None;
        }
        self.commit(next)?;
        self.event(uptime, "Decommissioned");
        Ok(())
    }

    /// The managed state for the admin page.
    pub(crate) fn managed_json(&self) -> Value {
        let stored = self.state.managed.as_ref();
        let attempt = self.attempt.as_ref().map(|a| {
            let (step, reason) = match &a.step {
                Step::Requesting => ("requesting", None),
                Step::Pending => ("pending", None),
                Step::Approved => ("approved", None),
                Step::Testing(_) => ("testing", None),
                Step::Confirming(_) => ("confirming", None),
                Step::Failed(reason) => ("failed", Some(reason.as_str())),
            };
            json!({"url":a.url,"code":a.code,"fingerprint":a.pin.as_ref().map(hex),"step":step,"reason":reason,
                "trouble":a.trouble,"expires_ms":a.expires_ms})
        });
        json!({
            "mode":self.mode(),
            "url":stored.map(|m| &m.url),
            "fingerprint":stored.and_then(|m| m.pin.as_ref()).map(|p| hex(&p.0)),
            "enrollment":attempt,
            "backup":self.backup_json(),
            "standing":self.standing(),
            // The relays that enroll along with this one.
            "remotes":self.remote_chain(),
            // The relay that enrolls and serves this one over LoRa.
            "bridge":self.radio_bridge().map(|link| link.peer),
        })
    }

    /// `managed…` admin routes.
    pub(crate) fn managed_route(&mut self, method: &str, path: &str, body: &[u8], uptime: u64) -> Result<Value> {
        match (method, path) {
            ("GET", "") => {}
            ("POST", "enroll") => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Enroll {
                    url: String,
                }
                let enroll: Enroll = serde_json::from_slice(body)?;
                self.start_enrollment(&enroll.url, uptime)?;
            }
            ("POST", "cancel") => {
                if self
                    .attempt
                    .as_ref()
                    .is_some_and(|a| !matches!(a.step, Step::Failed(_)))
                {
                    self.fail_enrollment("cancelled", uptime);
                }
            }
            ("POST", "decommission") => {
                // Typed confirmation: the relay's own ID.
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Confirm {
                    confirm: String,
                }
                let confirm: Confirm = serde_json::from_slice(body)?;
                if confirm.confirm != self.id.to_string() {
                    return Err(Error::Settings);
                }
                self.decommission(uptime)?;
            }
            _ => return Err(Error::NotFound),
        }
        Ok(self.managed_json())
    }
}

impl<S: Store> Relay<S> {
    /// How often a managed relay republishes its status: the central heartbeat, 60 s until settings name one.
    pub fn managed_heartbeat_s(&self) -> u64 {
        let central = self.state.managed.as_ref().and_then(|m| m.heartbeat_s);
        u64::from(central.unwrap_or(60))
    }

    /// The topics a managed relay subscribes to under `root`: central content, settings, the display list and
    /// one-time commands.
    pub fn managed_topics(&self, root: &str) -> [String; 4] {
        MANAGED_SUFFIXES.map(|suffix| format!("{root}/relay/{}/{suffix}", self.id))
    }

    /// `relay/R/status` for a managed relay with a broker session. `address` is the station IPv4 address on Wi-Fi.
    /// `memory` is free internal RAM, its low-water mark and free PSRAM.
    pub fn managed_status(
        &self,
        uptime: u64,
        observed_ms: Option<u64>,
        rssi_dbm: Option<i8>,
        address: Option<std::net::Ipv4Addr>,
        memory: [u32; 3],
    ) -> Result<Vec<u8>> {
        // A remote relay without Wi-Fi fetches nothing until somebody brings some.
        let waiting = self.via_bridge() && address.is_none();
        let package = |status: Option<PackageStatus>| {
            status.map(|status| match status.state {
                PackageState::Fetching if waiting => PackageStatus {
                    state: PackageState::Waiting,
                    ..status
                },
                _ => status,
            })
        };
        managed::encode(&managed::RelayStatus {
            v: managed::VERSION,
            relay: self.id,
            observed_ms,
            mode: self.mode(),
            model: crate::MODEL.into(),
            firmware: crate::VERSION.into(),
            build: self.build.clone(),
            uptime_s: uptime,
            rssi_dbm,
            address,
            content_revision: self.state.managed.as_ref().and_then(|m| m.content),
            displays: self.display_count() as u32,
            display_firmware: package(self.display_package_status()),
            relay_firmware: package(self.relay_image_status()),
            heap_free: Some(memory[0]),
            heap_min: Some(memory[1]),
            psram_free: Some(memory[2]),
            // The bridge subscribes to a remote relay's commands.
            features: if self.remote_pairing || self.via_bridge() {
                vec![managed::FEATURE_REMOTE_PAIRING.into()]
            } else {
                Vec::new()
            },
            link: None,
        })
        .map_err(|_| Error::Malformed)
    }
}

/// Split `text` into lines of at most `width` characters at spaces.
fn wrap(text: &str, width: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.chars().take(width).collect()),
        }
    }
    lines.join("\n")
}

impl<S: Store> Relay<S> {
    /// The OLED screen for an enrollment with Politburo, if there is one: the code to compare with Politburo's page
    /// while the despot decides, then the progress, or why it ended. At most 8 lines of 20 characters. An ended
    /// attempt shows for five minutes.
    pub fn enrollment_screen(&self, suffix: &str, uptime: u64) -> Option<String> {
        let a = self.attempt.as_ref()?;
        let heading = "Politburo enrollment";
        let screen = match &a.step {
            Step::Requesting => {
                let state = if a.trouble.is_some() {
                    "No answer yet;\nretrying"
                } else {
                    "Contacting\nPolitburo"
                };
                format!("{heading}\nCode {}\n\n{state}\n\nHopaganda-{suffix}", a.code)
            }
            Step::Pending => {
                format!(
                    "{heading}\nCode {}\n\nCompare the code\nand approve it in\nPolitburo\nHopaganda-{suffix}",
                    a.code
                )
            }
            Step::Approved => format!("{heading}\n\nApproved\nCollecting the\ncredentials"),
            Step::Testing(_) => format!("{heading}\n\nApproved\nTesting the broker"),
            Step::Confirming(_) => format!("{heading}\n\nApproved\nConfirming"),
            Step::Failed(_) if uptime.saturating_sub(a.ended_s) >= 300 => return None,
            Step::Failed(reason) => format!("Enrollment ended\n\n{}", wrap(reason, 20)),
        };
        Some(screen)
    }
}

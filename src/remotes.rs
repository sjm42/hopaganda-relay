// SPDX-License-Identifier: MIT
//! Relays managed over LoRa. A bridge that Politburo manages brings its remote relays along: it reports whom it is
//! paired with, has them enrolled, and carries their ordinary MQTT records over the radio, byte for byte. A remote
//! relay gets no credentials of its own; it is managed through its bridge for as long as it is paired with one. A
//! bridge that nobody manages passes on its own content instead.
//!
//! What the bridge keeps here is in RAM only. After a restart the broker has the records again, and the remote relay
//! sends its reports in a new session.
use crate::{
    Content, Error, Message, Relay, Result, Store, Target,
    lora::{Digest, End, LinkConfig, Outgoing, Role, Stream, Vitals, digest, unpack},
    managed::{Managed, Mode, Outcome, Stored},
    upload::{Listener, code_name},
    wire,
};
use hopaganda_proto::{
    DeviceId,
    managed::{
        self as central, Availability, Decision, DisplayStatus, ErrorCode, ErrorReply, Fingerprint, LinkStatus,
        PairingReply, PairingRequest, RelayCommand, RelayStatus, RemoteDetails, RemoteEnrollment, RemoteLink,
        RemoteList, RemoteOffer, RemotePairing, RemoteReply, RemoteState,
    },
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;

/// How often a bridge tells Politburo whom it is paired with, also without a reason.
const LIST_S: u64 = 3600;
/// A remote relay counts as offline after this many exchanges without an answer.
const OFFLINE_AFTER: u32 = 3;
/// Bytes of reports in one bundle before compression; a larger report travels alone.
const BUNDLE_BYTES: usize = 6000;
/// Reports a bridge keeps of one remote relay. It has at most one for each display and a few of its own.
const MAX_REPORTS: usize = 2 * crate::MAX_DISPLAYS + 8;
const REMOVED: &[u8] = b"removed";

/// Reports that go to Politburo another way than on a topic of their own.
const DETAILS: &str = "details";
const PAIRINGS: &str = "pairings";
const STATUS: &str = "status";
const COMMAND_REPORT: &str = "command/reported";
/// Followed by the part's index.
const BACKUP: &str = "backup/";

/// On whose behalf a remote relay is served.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Footing {
    /// The bridge's own content.
    Mirror,
    /// Nobody knows yet, or nobody may decide: leave everything as it is.
    Hold,
    /// Politburo's.
    Managed,
    /// Politburo removed the relay.
    Removed,
}

/// A backup on its way: its SHA-256, and what has arrived.
struct BackupParts {
    digest: [u8; 32],
    parts: Vec<Option<Vec<u8>>>,
}

/// A bridge's view of one remote relay.
struct RemoteRelay {
    link: RemoteLink,
    /// What Politburo said about it last, and whether it did so since the broker session began.
    state: Option<RemoteState>,
    confirmed: bool,
    /// Its MQTT topics subscribed in this session.
    subscribed: usize,
    /// Politburo's records for it.
    down: BTreeMap<Stream, Outgoing>,
    /// When the command among them expires, in uptime seconds.
    command_until: u64,
    /// Counts changes of what it should hold.
    changes: u64,
    /// Its retained reports by topic, and whether each is still to be published.
    reports: BTreeMap<String, (Vec<u8>, bool)>,
    /// Command reports to publish once.
    live: Vec<Vec<u8>>,
    details: Option<RemoteDetails>,
    /// Politburo refused to enroll it with these details.
    refused: bool,
    /// When to retry an enrollment Politburo rate-limited.
    enroll_at: u64,
    /// Its displays without approval, and Politburo's answers about them.
    pairings: Vec<PairingRequest>,
    answered: Vec<(PairingRequest, Decision)>,
    /// Its backup: the SHA-256 and the parts so far, and the whole one until Politburo has answered.
    parts: Option<BackupParts>,
    backup: Option<([u8; 32], Vec<u8>)>,
    status: Option<RelayStatus>,
    vitals: Option<Vitals>,
    heard: Option<LinkStatus>,
    observed_ms: Option<u64>,
    /// The status changed since it was published, or was heard again after so long.
    status_at: Option<u64>,
    fresh: bool,
    failures: u32,
    /// Whether it answers, once known, and what was published about that.
    online: Option<bool>,
    online_published: Option<bool>,
}

impl RemoteRelay {
    fn new(link: RemoteLink) -> Self {
        Self {
            link,
            state: None,
            confirmed: false,
            subscribed: 0,
            down: BTreeMap::new(),
            command_until: 0,
            changes: 0,
            reports: BTreeMap::new(),
            live: Vec::new(),
            details: None,
            refused: false,
            enroll_at: 0,
            pairings: Vec::new(),
            answered: Vec::new(),
            parts: None,
            backup: None,
            status: None,
            vitals: None,
            heard: None,
            observed_ms: None,
            status_at: None,
            fresh: false,
            failures: 0,
            online: None,
            online_published: None,
        }
    }

    /// The relay for people: its hostname, once known, and its ID.
    fn label(&self) -> String {
        match self.details.as_ref().map(|details| details.import.hostname.as_str()) {
            Some(name) if !name.is_empty() => format!("{name} ({})", self.link.relay),
            _ => self.link.relay.to_string(),
        }
    }

    fn set(&mut self, stream: Stream, record: Vec<u8>) {
        let record = Outgoing::new(stream, record);
        if self.down.get(&stream) != Some(&record) {
            self.down.insert(stream, record);
            self.changes += 1;
        }
    }

    fn drop_record(&mut self, stream: Stream) {
        self.changes += u64::from(self.down.remove(&stream).is_some());
    }

    /// Take over Politburo's word about this relay.
    fn stand(&mut self, state: RemoteState) {
        self.confirmed = true;
        if self.state.replace(state) == Some(state) {
            return;
        }
        self.changes += 1;
        self.subscribed = 0;
        if state != RemoteState::Enrolled {
            self.down.clear();
        }
    }

    /// Rejected displays that are still paired, for the remote relay to remove.
    fn refresh_rejected(&mut self) {
        let pairings = &self.pairings;
        self.answered.retain(|(request, _)| {
            pairings
                .iter()
                .any(|p| p.display == request.display && p.bond == request.bond)
        });
        let mut ids = Vec::new();
        let mut bonds = Vec::new();
        for (request, _) in self.answered.iter().filter(|(_, d)| *d == Decision::Rejected) {
            if let Some(bond) = request.bond {
                bonds.extend_from_slice(&request.display.0);
                bonds.extend_from_slice(&bond.0);
            } else {
                ids.extend_from_slice(&request.display.0);
            }
        }
        for (stream, bytes) in [(Stream::Rejected, ids), (Stream::RejectedBond, bonds)] {
            if bytes.is_empty() {
                self.drop_record(stream);
            } else {
                self.set(stream, bytes);
            }
        }
    }

    /// Take one part of a backup, and keep the backup once it is whole.
    fn take_backup(&mut self, index: usize, payload: &[u8]) {
        let Some((digest, [count, part @ ..])) = payload.split_first_chunk::<32>() else {
            return;
        };
        let count = usize::from(*count);
        let current = self
            .parts
            .take()
            .filter(|p| p.digest == *digest && p.parts.len() == count);
        let BackupParts { parts, .. } = self.parts.insert(current.unwrap_or_else(|| BackupParts {
            digest: *digest,
            parts: vec![None; count],
        }));
        if let Some(slot) = parts.get_mut(index) {
            *slot = Some(part.to_vec());
        }
        if parts.iter().all(Option::is_some) {
            let bytes: Vec<u8> = parts.iter().flatten().flatten().copied().collect();
            self.parts = None;
            if bytes.len() <= central::MAX_ARCHIVE_BYTES && Sha256::digest(&bytes).as_slice() == digest {
                self.backup = Some((*digest, bytes));
            }
        }
    }

    /// Politburo stored or refused the backup: the remote relay is told, and sends that one no more.
    fn settle_backup(&mut self, stored: bool) {
        if let Some((digest, _)) = self.backup.take() {
            self.set(Stream::Backup, [&[u8::from(stored)][..], &digest].concat());
        }
    }

    fn take_reports(&mut self, bundle: &[u8]) {
        for (topic, payload) in split_bundle(bundle) {
            match topic {
                DETAILS => {
                    if let Ok(details) = central::decode::<RemoteDetails>(payload) {
                        self.refused &= self.details.as_ref() == Some(&details);
                        self.details = Some(details);
                    }
                }
                PAIRINGS => {
                    let requests = serde_json::from_slice::<Vec<PairingRequest>>(payload).unwrap_or_default();
                    self.pairings = requests.into_iter().take(crate::MAX_DISPLAYS).collect();
                    self.refresh_rejected();
                }
                STATUS => {
                    if let Ok(status) = central::decode::<RelayStatus>(payload)
                        && status.relay == self.link.relay
                    {
                        self.status = Some(status);
                        self.fresh = true;
                    }
                }
                COMMAND_REPORT => {
                    if self.live.len() < 32 {
                        self.live.push(payload.to_vec());
                    }
                }
                _ if topic.starts_with(BACKUP) => {
                    if let Ok(index) = topic[BACKUP.len()..].parse() {
                        self.take_backup(index, payload);
                    }
                }
                _ if (matches!(topic, "reported" | "config/reported") || display_topic(topic))
                    && (self.reports.len() < MAX_REPORTS || self.reports.contains_key(topic)) =>
                {
                    self.reports.insert(topic.into(), (payload.to_vec(), true));
                }
                _ => (),
            }
        }
    }

    fn enrolled(&self) -> bool {
        self.confirmed && self.state == Some(RemoteState::Enrolled)
    }

    /// `relay/R/status` as the bridge last heard it.
    fn composed_status(&self) -> Option<Vec<u8>> {
        let kib = |value: u16| Some(u32::from(value) * 1024);
        let vitals = self.vitals?;
        let status = RelayStatus {
            observed_ms: self.observed_ms,
            uptime_s: vitals.uptime_s.into(),
            heap_free: kib(vitals.heap_free),
            heap_min: kib(vitals.heap_min),
            psram_free: kib(vitals.psram_free),
            link: self.heard,
            ..self.status.clone()?
        };
        central::encode(&status).ok()
    }
}

fn display_topic(topic: &str) -> bool {
    topic
        .strip_prefix("display/")
        .and_then(|rest| rest.strip_suffix("/status"))
        .is_some_and(|id| id.parse::<DeviceId>().is_ok())
}

/// A bridge's remote relays.
#[derive(Default)]
pub(crate) struct Remotes {
    relays: Vec<RemoteRelay>,
    /// The broker session is up.
    session: bool,
    /// Politburo knows the current pairings; when to tell it again regardless.
    listed: bool,
    list_at: u64,
    /// Politburo predates remote relays.
    unsupported: bool,
    failures: u32,
    retry_at: u64,
}

impl Remotes {
    pub(crate) fn any(&self) -> bool {
        !self.relays.is_empty()
    }
}

/// A request about remote relays, to run off the relay lock.
pub struct RemotesJob {
    pub to: Listener,
    pub method: &'static str,
    pub path: String,
    pub body: Vec<u8>,
    /// The `Content-Digest` header.
    pub digest: Option<String>,
    ask: Ask,
}

enum Ask {
    List(Vec<RemoteLink>),
    Enroll(DeviceId),
    Pairing(DeviceId, PairingRequest),
    Backup(DeviceId),
}

/// One publication for a remote relay.
pub struct RemotePublication {
    /// Below the topic root.
    pub topic: String,
    pub payload: Vec<u8>,
    pub retain: bool,
}

/// What a bridge learned in an exchange.
pub struct Exchange {
    pub end: End,
    pub vitals: Option<Vitals>,
    pub heard: Option<LinkStatus>,
    /// The remote relay asked for it, so Politburo hears of it at once.
    pub asked: bool,
    pub bundle: Option<Vec<u8>>,
}

impl<S: Store> Relay<S> {
    /// Bring the remote relays in line with the pairings. What is known of those that stay is kept.
    pub(crate) fn sync_remotes(&mut self) {
        let mut before = std::mem::take(&mut self.remotes.relays);
        let links = self.radio_links();
        let old: Vec<RemoteLink> = before.iter().map(|r| r.link).collect();
        for config in links.iter().filter(|link| link.role == Role::Bridge) {
            let (Ok(relay), Some(pairing)) = (config.peer.parse(), config.mark(self.id)) else {
                continue;
            };
            let link = RemoteLink { relay, pairing };
            let known = before.iter().position(|r| r.link == link);
            let entry = known.map_or_else(|| RemoteRelay::new(link), |at| before.swap_remove(at));
            self.remotes.relays.push(entry);
        }
        if !self.remotes.relays.iter().map(|r| r.link).eq(old) {
            self.remotes.listed = false;
            self.remotes.retry_at = 0;
        }
    }

    fn remote(&mut self, relay: DeviceId) -> Option<&mut RemoteRelay> {
        self.remotes.relays.iter_mut().find(|r| r.link.relay == relay)
    }

    fn footing(&self, remote: &RemoteRelay) -> Footing {
        if !self.managed() {
            return Footing::Mirror;
        }
        if self.mode() != Mode::Managed {
            return Footing::Hold;
        }
        match remote.state {
            Some(RemoteState::Enrolled) => Footing::Managed,
            Some(RemoteState::Removed) => Footing::Removed,
            None if self.remotes.unsupported => Footing::Mirror,
            None | Some(RemoteState::Unknown | RemoteState::Elsewhere) => Footing::Hold,
        }
    }

    /// The remote relays as they go into this relay's enrollment request.
    pub(crate) fn remote_offers(&self) -> Vec<RemoteOffer> {
        let offers = self.remotes.relays.iter().map(|remote| RemoteOffer {
            link: remote.link,
            details: remote.details.clone(),
        });
        offers.collect()
    }

    /// The same for the administrator, before and while this relay enrolls. A remote relay without `displays` has not
    /// been heard from since the start.
    pub(crate) fn remote_chain(&self) -> Vec<Value> {
        let remotes = self.remotes.relays.iter().map(|remote| {
            let import = remote.details.as_ref().map(|details| &details.import);
            json!({
                "relay": remote.link.relay.to_string(),
                "hostname": import.map(|i| &i.hostname),
                "displays": import.map(|i| i.displays.iter().map(|d| match d.name.as_str() {
                    "" => d.display.to_string(),
                    name => name.to_owned(),
                }).collect::<Vec<_>>()),
            })
        });
        remotes.collect()
    }

    /// This relay and its remote ones with their displays, as far as this relay knows, for the administrator.
    pub(crate) fn fleet_json(&mut self, uptime: u64) -> Value {
        let displays = self.fleet_displays(uptime);
        let own = json!({
            "relay":self.id,"hostname":self.state.settings.hostname,"firmware":crate::VERSION,"build":self.build,
            "mode":self.mode(),"displays":displays,
        });
        let remotes = self.remotes.relays.iter().map(|remote| {
            let import = remote.details.as_ref().map(|details| &details.import);
            let record = remote.down.get(&Stream::Displays);
            let approved = record.and_then(|r| central::decode::<central::RelayDisplays>(&r.record).ok());
            let serves = remote.status.as_ref().and_then(|status| status.content_revision);
            let displays = import.map(|import| {
                let show = |display: &central::DisplayImport| {
                    let id = display.display;
                    let report = remote.reports.get(&format!("display/{id}/status"));
                    let seen = report.and_then(|(status, _)| central::decode::<DisplayStatus>(status).ok());
                    let listed = approved
                        .as_ref()
                        .map(|list| list.displays.iter().find(|a| a.display == id && a.bond == display.bond));
                    let name = listed.flatten().map_or(&display.name, |a| &a.name);
                    let current = |held: Option<u64>| held.is_some() && held == serves;
                    json!({
                        "id":id,"name":name,"model":display.model,"approved":listed.is_none_or(|a| a.is_some()),
                        "firmware":seen.as_ref().map_or(&display.firmware, |s| &s.firmware),
                        "build":seen.as_ref().and_then(|s| s.build.as_ref()),
                        "seen":seen.as_ref().map(|s| json!({
                            "utc":s.observed_ms.map(|ms| ms / 1000),"rssi_dbm":s.rssi_dbm,"battery_mv":s.battery_mv,
                            "battery_since":s.battery_since_ms.map(|ms| ms / 1000),"full":s.full_ms.map(|ms| ms / 1000),
                            "power":s.power,"stored_current":current(s.content.stored),
                            "applied_current":current(s.content.applied),
                        })),
                    })
                };
                import.displays.iter().map(show).collect::<Vec<_>>()
            });
            let details = remote.details.as_ref();
            let status = remote.status.as_ref();
            json!({
                "relay":remote.link.relay,"hostname":import.map(|i| &i.hostname),
                "firmware":status.map(|s| &s.firmware).or(details.map(|d| &d.firmware)),
                "build":status.map_or(details.and_then(|d| d.build.as_ref()), |s| s.build.as_ref()),
                "address":status.and_then(|s| s.address),"online":remote.online,"displays":displays,
                "standing":self.remote_standing(remote.link.relay),
            })
        });
        json!({"own":own,"remotes":remotes.collect::<Vec<_>>()})
    }

    /// How a paired remote relay is served, for the administrator.
    pub(crate) fn remote_standing(&self, relay: DeviceId) -> Option<&'static str> {
        let remote = self.remotes.relays.iter().find(|r| r.link.relay == relay)?;
        Some(match (self.footing(remote), remote.state) {
            (Footing::Mirror, _) => "mirrors this relay",
            (Footing::Managed, _) => "managed",
            (Footing::Removed, _) => "removed in Politburo",
            (Footing::Hold, Some(RemoteState::Elsewhere)) => "enrolled elsewhere",
            (Footing::Hold, Some(RemoteState::Unknown)) if remote.refused => "enrollment refused",
            (Footing::Hold, Some(RemoteState::Unknown)) => "enrolling",
            (Footing::Hold, _) => "waiting for Politburo",
        })
    }

    /// Changes whenever [`Self::remote_records`] may have.
    pub fn remote_revision(&self, relay: DeviceId) -> u64 {
        let Some(remote) = self.remotes.relays.iter().find(|r| r.link.relay == relay) else {
            return 0;
        };
        let footing = self.footing(remote);
        let changes = match footing {
            Footing::Mirror => self.state.revision,
            _ => remote.changes,
        };
        changes << 2 | footing as u64
    }

    /// The records the remote relay should hold, in the order to send them.
    pub fn remote_records(&mut self, relay: DeviceId, uptime: u64) -> Vec<Outgoing> {
        let Some(remote) = self.remotes.relays.iter().find(|r| r.link.relay == relay) else {
            return Vec::new();
        };
        match self.footing(remote) {
            Footing::Hold => Vec::new(),
            Footing::Mirror => self.mirror(relay).into_iter().collect(),
            Footing::Removed => vec![Outgoing::new(Stream::Removed, REMOVED.to_vec())],
            Footing::Managed => {
                if let Some(remote) = self.remote(relay)
                    && uptime >= remote.command_until
                {
                    remote.down.remove(&Stream::Command);
                }
                let remote = self.remotes.relays.iter().find(|r| r.link.relay == relay);
                let records = remote.into_iter().flat_map(|r| r.down.values().cloned());
                records.chain(self.politburo_record()).collect()
            }
        }
    }

    /// Where Politburo's device listener is.
    fn politburo_record(&self) -> Option<Outgoing> {
        let m = self.state.managed.as_ref()?;
        let record = [&m.pin?.0[..], m.url.as_bytes()].concat();
        (!m.url.is_empty()).then(|| Outgoing::new(Stream::Politburo, record))
    }

    /// This relay's own content for a remote one; none before anything was set here.
    fn mirror(&self, relay: DeviceId) -> Option<Outgoing> {
        if self.state.revision == 0 {
            return None;
        }
        let content = Content {
            target: Target::Relay(relay),
            ..self.content(&self.state)
        };
        Some(Outgoing {
            stream: Stream::Mirror,
            record: wire::encode(&Message::Content(content)).ok()?,
            digest: self.mirror_digest(),
        })
    }

    /// What the content says, without its revision and time, which each relay counts for itself.
    fn mirror_digest(&self) -> Digest {
        let content = Content {
            target: Target::Relay(DeviceId([0; 6])),
            revision: 1,
            issued_at: None,
            operation: self.state.directive.clone(),
        };
        wire::encode(&Message::Content(content)).map_or([0; 8], |bytes| digest(&bytes))
    }

    /// Record an exchange with a remote relay.
    pub fn remote_heard(&mut self, relay: DeviceId, exchange: Exchange, uptime: u64, utc_ms: Option<u64>) {
        let Some(remote) = self.remote(relay) else { return };
        let before = remote.online;
        if exchange.end == End::NoAnswer {
            remote.failures += 1;
            if remote.failures >= OFFLINE_AFTER {
                remote.online = Some(false);
            }
        } else {
            remote.failures = 0;
            remote.online = Some(true);
            remote.vitals = exchange.vitals.or(remote.vitals);
            remote.heard = exchange.heard.or(remote.heard);
            remote.observed_ms = utc_ms;
            remote.fresh |= exchange.asked;
        }
        if let Some(bundle) = exchange.bundle {
            remote.take_reports(&bundle);
        }
        let label = remote.label();
        let event = match remote.online.filter(|online| before != Some(*online)) {
            Some(true) => {
                let signal = remote
                    .heard
                    .map(|heard| format!(", {} dBm", heard.rssi_dbm))
                    .unwrap_or_default();
                format!("Relay {label} answers over LoRa{signal}")
            }
            Some(false) => format!("Relay {label} does not answer over LoRa"),
            None => return,
        };
        self.event(uptime, event);
    }

    /// The broker session came up or ended. Politburo's word is asked for anew: a relay may have been removed
    /// meanwhile, and the broker disconnects a client that publishes where it must not.
    pub fn remotes_session(&mut self, up: bool) {
        let remotes = &mut self.remotes;
        remotes.session = up;
        remotes.listed &= remotes.relays.is_empty();
        remotes.retry_at = 0;
        for remote in &mut remotes.relays {
            remote.confirmed = false;
            remote.subscribed = 0;
            remote.answered.retain(|(_, decision)| *decision == Decision::Rejected);
            // The broker keeps retained messages in RAM only.
            remote.reports.values_mut().for_each(|(_, pending)| *pending = true);
            remote.status_at = None;
            remote.online_published = None;
        }
    }

    /// The next topic to subscribe to for a remote relay, below the root.
    pub fn remote_subscription(&mut self) -> Option<String> {
        let suffixes = crate::managed::MANAGED_SUFFIXES;
        let mut remotes = self.remotes.relays.iter_mut();
        let remote =
            remotes.find(|r| r.confirmed && r.state == Some(RemoteState::Enrolled) && r.subscribed < suffixes.len())?;
        let suffix = suffixes[remote.subscribed];
        remote.subscribed += 1;
        Some(format!("relay/{}/{suffix}", remote.link.relay))
    }

    /// A publication for a remote relay, on `topic` below the root. False if it is for none of them.
    pub(crate) fn remote_input(&mut self, topic: &str, payload: &[u8], uptime: u64, utc: Option<u64>) -> bool {
        let Some((relay, suffix)) = topic.strip_prefix("relay/").and_then(|rest| rest.split_once('/')) else {
            return false;
        };
        let stream = match suffix {
            "set" => Stream::Content,
            "config" => Stream::Config,
            "displays" => Stream::Displays,
            "command" => Stream::Command,
            _ => return false,
        };
        let Some(remote) = relay.parse().ok().and_then(|relay| self.remote(relay)) else {
            return false;
        };
        if remote.state != Some(RemoteState::Enrolled) || payload.is_empty() || payload.len() > central::MAX_BODY_BYTES
        {
            return true;
        }
        if stream == Stream::Command {
            let now_ms = utc.unwrap_or_default() * 1000;
            let left_ms = central::decode::<RelayCommand>(payload).map_or(0, |c| c.expires_ms.saturating_sub(now_ms));
            if left_ms == 0 {
                return true;
            }
            remote.command_until = uptime + left_ms.min(central::MAX_COMMAND_TTL_MS).div_ceil(1000);
        }
        remote.set(stream, payload.to_vec());
        true
    }

    /// What to publish for remote relays now, a few records at a time.
    pub fn remote_publications(&mut self, uptime: u64) -> Vec<RemotePublication> {
        const AT_ONCE: usize = 4;
        let heartbeat_s = self.managed_heartbeat_s();
        let mut out = Vec::new();
        if self.mode() != Mode::Managed {
            return out;
        }
        for remote in &mut self.remotes.relays {
            if !remote.confirmed || remote.state != Some(RemoteState::Enrolled) {
                continue;
            }
            let prefix = format!("relay/{}", remote.link.relay);
            let mut publish = |suffix: &str, payload, retain| {
                out.push(RemotePublication {
                    topic: format!("{prefix}/{suffix}"),
                    payload,
                    retain,
                });
                out.len() >= AT_ONCE
            };
            let mut full = false;
            if let Some(online) = remote.online.filter(|_| remote.online_published != remote.online) {
                remote.online_published = remote.online;
                let state = if online {
                    Availability::Online
                } else {
                    Availability::Offline
                };
                full = publish("availability", state.as_bytes().to_vec(), true);
            }
            while !full && !remote.live.is_empty() {
                full = publish(COMMAND_REPORT, remote.live.remove(0), false);
            }
            for (topic, (payload, pending)) in &mut remote.reports {
                if !full && std::mem::take(pending) {
                    full = publish(topic, payload.clone(), true);
                }
            }
            let due = remote.status_at.is_none_or(|at| uptime >= at + heartbeat_s);
            if !full
                && (due || remote.fresh)
                && remote.online == Some(true)
                && let Some(status) = remote.composed_status()
            {
                remote.fresh = false;
                remote.status_at = Some(uptime);
                full = publish(STATUS, status, true);
            }
            if full {
                break;
            }
        }
        out
    }

    /// The next request about remote relays, if one is due.
    pub fn remotes_due(&mut self, uptime: u64) -> Option<RemotesJob> {
        let remotes = &self.remotes;
        if !remotes.session || uptime < remotes.retry_at {
            return None;
        }
        // An ordinary relay asks nothing. One with LoRa says once that it has no pairings, in case it lost some.
        if remotes.relays.is_empty() && (remotes.listed || !self.radio_enabled()) {
            return None;
        }
        let to = self.listener()?;
        let list_due = !remotes.listed || uptime >= remotes.list_at;
        let (path, body, ask) = if list_due {
            let links: Vec<_> = remotes.relays.iter().map(|r| r.link).collect();
            let list = RemoteList { remotes: links.clone() };
            ("".into(), central::encode(&list).ok()?, Ask::List(links))
        } else if let Some((link, details)) = remotes.relays.iter().find_map(|r| {
            let wanted = r.state == Some(RemoteState::Unknown) && !r.refused && uptime >= r.enroll_at;
            Some((r.link, r.details.clone().filter(|_| wanted)?))
        }) {
            let body = central::encode(&RemoteEnrollment { link, details }).ok()?;
            ("/enroll".into(), body, Ask::Enroll(link.relay))
        } else if let Some((relay, pairing)) = remotes.relays.iter().filter(|r| r.enrolled()).find_map(|r| {
            let open = |p: &&PairingRequest| !r.answered.iter().any(|(answered, _)| answered == *p);
            Some((r.link.relay, r.pairings.iter().find(open)?.clone()))
        }) {
            let body = central::encode(&RemotePairing {
                relay,
                pairing: pairing.clone(),
            });
            let ask = Ask::Pairing(relay, pairing);
            ("/displays/pending".into(), body.ok()?, ask)
        } else {
            let (relay, digest, bytes) = remotes.relays.iter().filter(|r| r.enrolled()).find_map(|r| {
                let (digest, bytes) = r.backup.as_ref()?;
                Some((r.link.relay, digest, bytes.clone()))
            })?;
            return Some(RemotesJob {
                to,
                method: "PUT",
                path: format!("/device/v1/remotes/{relay}/backup"),
                body: bytes,
                digest: Some(crate::upload::content_digest(digest)),
                ask: Ask::Backup(relay),
            });
        };
        let path: String = path;
        Some(RemotesJob {
            to,
            method: "POST",
            path: format!("/device/v1/remotes{path}"),
            body,
            digest: None,
            ask,
        })
    }

    /// Record Politburo's answer and say what happened, for the console.
    pub fn remotes_answer(&mut self, job: &RemotesJob, outcome: Outcome, uptime: u64) -> String {
        if let (Ask::Backup(relay), Outcome::Answer { status: 200 | 201, .. }) = (&job.ask, &outcome) {
            self.remotes.failures = 0;
            if let Some(remote) = self.remote(*relay) {
                remote.settle_backup(true);
            }
            return format!("Politburo has the backup of relay {relay}, {} bytes", job.body.len());
        }
        let (reason, code, retry_after_s) = match outcome {
            Outcome::Answer { status: 200, body, .. } => match self.remotes_accept(&job.ask, &body, uptime) {
                Some(text) => {
                    self.remotes.failures = 0;
                    return text;
                }
                None => ("unreadable answer".into(), None, None),
            },
            Outcome::Answer {
                status,
                body,
                retry_after_s,
                ..
            } => {
                let code = central::decode::<ErrorReply>(&body).ok().map(|e| e.error);
                let name = code.map_or_else(|| "no error code".into(), code_name);
                (format!("Politburo answered {status} ({name})"), code, retry_after_s)
            }
            Outcome::Unreachable { reason, .. } => (reason, None, None),
            Outcome::Broker(_) => ("unexpected answer".into(), None, None),
        };
        match (&job.ask, code) {
            (Ask::List(_), Some(ErrorCode::NotFound)) => {
                self.remotes.unsupported = true;
                self.remotes.listed = true;
                self.remotes.list_at = uptime + LIST_S;
                return "Politburo does not know remote relays yet; they mirror this one".into();
            }
            (Ask::Enroll(relay), Some(ErrorCode::Invalid)) => {
                // The same details would be refused again.
                if let Some(remote) = self.remote(*relay) {
                    remote.refused = true;
                }
                self.event(uptime, format!("Politburo refused relay {relay}: {reason}"));
                return format!("relay {relay}: {reason}");
            }
            (Ask::Enroll(relay), Some(ErrorCode::RateLimited)) => {
                let wait = retry_after_s.unwrap_or(60);
                if let Some(remote) = self.remote(*relay) {
                    remote.enroll_at = uptime.saturating_add(wait);
                }
                return format!("relay {relay}: {reason}; trying again in {wait} s");
            }
            (Ask::Pairing(relay, request), Some(ErrorCode::Invalid)) => {
                if let Some(remote) = self.remote(*relay) {
                    remote.answered.push((request.clone(), Decision::Pending));
                }
                return format!("display {} of relay {relay}: {reason}", request.display);
            }
            (
                Ask::Backup(relay),
                Some(
                    ErrorCode::Invalid | ErrorCode::TooLarge | ErrorCode::DigestMismatch | ErrorCode::IdentityMismatch,
                ),
            ) => {
                if let Some(remote) = self.remote(*relay) {
                    remote.settle_backup(false);
                }
                return format!("backup of relay {relay}: {reason}");
            }
            // Removed meanwhile, or no longer known here: ask who is.
            (
                Ask::Enroll(_) | Ask::Pairing(..) | Ask::Backup(_),
                Some(ErrorCode::NotFound | ErrorCode::AlreadyActive),
            ) => {
                self.remotes.listed = false;
            }
            _ => (),
        }
        self.remotes.failures = self.remotes.failures.saturating_add(1);
        let wait = self.backoff(self.remotes.failures, retry_after_s);
        self.remotes.retry_at = uptime + wait;
        format!("{reason}; trying again in {wait} s")
    }

    fn remotes_accept(&mut self, ask: &Ask, body: &[u8], uptime: u64) -> Option<String> {
        if let Ask::Pairing(relay, request) = ask {
            let state = central::decode::<PairingReply>(body).ok()?.state;
            if let Some(remote) = self.remote(*relay) {
                remote
                    .answered
                    .retain(|(answered, _)| answered.display != request.display);
                remote.answered.push((request.clone(), state));
                remote.refresh_rejected();
            }
            return Some(format!("display {} of relay {relay}: {}", request.display, name(state)));
        }
        let reply: RemoteReply = central::decode(body).ok()?;
        if let Ask::List(links) = ask {
            // An answer about pairings that have changed since does not count.
            if !links.iter().copied().eq(self.remotes.relays.iter().map(|r| r.link)) {
                return Some("the pairings changed meanwhile".into());
            }
            self.remotes.unsupported = false;
            self.remotes.listed = true;
            self.remotes.list_at = uptime + LIST_S;
        }
        let mut told = Vec::new();
        for standing in &reply.remotes {
            let Some(remote) = self.remote(standing.relay) else {
                continue;
            };
            let before = remote.state;
            remote.stand(standing.state);
            told.push(format!("relay {} {}", standing.relay, name(standing.state)));
            if before != Some(standing.state) {
                let what = match standing.state {
                    RemoteState::Unknown => "is to be enrolled with Politburo",
                    RemoteState::Enrolled => "is managed by Politburo",
                    RemoteState::Removed => "was removed in Politburo",
                    RemoteState::Elsewhere => "is enrolled elsewhere",
                };
                let label = remote.label();
                self.event(uptime, format!("Relay {label} {what}"));
            }
        }
        Some(if told.is_empty() {
            "none".into()
        } else {
            told.join(", ")
        })
    }
}

fn name(state: impl serde::Serialize) -> String {
    let value = serde_json::to_value(state).ok();
    value.and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// One report: its topic, its payload, and a digest that changes only with what the bridge should hear about at once.
struct Report {
    topic: String,
    payload: Vec<u8>,
    urgent: Digest,
}

/// What a remote relay has told its bridge in this session.
#[derive(Default)]
pub(crate) struct Reports {
    /// By topic, the digest of the report and its urgent one.
    told: BTreeMap<String, (Digest, Digest)>,
    /// On their way: what `told` becomes once the bridge has them, and how many command reports.
    offered: Vec<(String, (Digest, Digest))>,
    offered_live: usize,
    /// Command reports not yet with the bridge.
    live: Vec<Vec<u8>>,
    /// The parts of a backup that is due.
    backup: Vec<Vec<u8>>,
}

/// Reports as sent: the topic's length and bytes, the payload's length and bytes, and so on.
fn add_to_bundle(bundle: &mut Vec<u8>, topic: &str, payload: &[u8]) {
    let (Ok(topic_len), Ok(payload_len)) = (u8::try_from(topic.len()), u16::try_from(payload.len())) else {
        return;
    };
    bundle.push(topic_len);
    bundle.extend(topic.as_bytes());
    bundle.extend(payload_len.to_le_bytes());
    bundle.extend(payload);
}

fn split_bundle(mut bundle: &[u8]) -> Vec<(&str, &[u8])> {
    let mut reports = Vec::new();
    while let Some((&len, rest)) = bundle.split_first()
        && let Some((topic, rest)) = rest.split_at_checked(len.into())
        && let Some((len, rest)) = rest.split_first_chunk::<2>()
        && let Some((payload, rest)) = rest.split_at_checked(u16::from_le_bytes(*len).into())
        && let Ok(topic) = str::from_utf8(topic)
    {
        reports.push((topic, payload));
        bundle = rest;
    }
    reports
}

impl<S: Store> Relay<S> {
    /// Whether Politburo manages this relay through a LoRa bridge: it has no credentials of its own.
    pub fn via_bridge(&self) -> bool {
        self.managed() && self.state.managed.as_ref().is_some_and(|m| m.credentials.is_none())
    }

    /// The bridge this relay is paired with, if it is a remote one.
    pub(crate) fn radio_bridge(&self) -> Option<LinkConfig> {
        self.radio_links().into_iter().find(|link| link.role == Role::Remote)
    }

    /// Which of the records the bridge named this relay holds, bit by bit.
    pub fn records_held(&self, records: &[(Option<Stream>, Digest)]) -> u8 {
        let managed = self.state.managed.as_ref();
        let ours = managed.filter(|m| m.mode == Stored::Managed && m.credentials.is_none());
        let held = |stream: Stream, digest: &Digest| match stream {
            Stream::Mirror => !self.managed() && self.mirror_digest() == *digest,
            Stream::Config => ours
                .and_then(|m| m.settings)
                .is_some_and(|s| s.digest.0[..8] == digest[..]),
            Stream::Displays => ours
                .and_then(|m| m.displays)
                .is_some_and(|s| s.digest.0[..8] == digest[..]),
            Stream::Content => ours.is_some() && self.central_digest() == Some(*digest),
            Stream::Removed => managed.is_none_or(|m| m.mode != Stored::Managed),
            Stream::Politburo => self.via_bridge() && self.politburo_record().is_some_and(|r| r.digest == *digest),
            Stream::Backup => self.backup_outcome_held(digest),
            // Dealt with once in a session, not held.
            Stream::Rejected | Stream::RejectedBond | Stream::Command => false,
        };
        let bits = records.iter().take(8).enumerate();
        bits.filter(|(_, (stream, digest))| stream.is_some_and(|stream| held(stream, digest)))
            .fold(0, |bits, (at, _)| bits | 1 << at)
    }

    /// The digest of the central content as Politburo sent it.
    fn central_digest(&self) -> Option<Digest> {
        let content = Content {
            revision: self.state.managed.as_ref()?.content?,
            ..self.content(&self.state)
        };
        wire::encode(&Message::Content(content))
            .ok()
            .map(|bytes| digest(&bytes))
    }

    /// Store a record that came over LoRa, still packed. A relay with credentials of its own takes none.
    pub fn accept_radio_record(&mut self, packed: &[u8], uptime: u64, utc: Option<u64>) -> Result<()> {
        if self.managed() && !self.via_bridge() {
            return Err(Error::Managed);
        }
        let (stream, record) = unpack(packed)?;
        let stream = Stream::parse(stream).ok_or(Error::Unsupported)?;
        match stream {
            Stream::Mirror => {
                if record.len() > wire::MAX_RECORD_BYTES {
                    return Err(Error::Malformed);
                }
                let content = wire::decode_content(&record, Target::Relay(self.id))?;
                self.leave_bridge(uptime)?;
                let issued_at = content.issued_at;
                self.submit(content.operation.into_owned(), None, uptime, issued_at)?;
                self.event(uptime, "Content received over LoRa");
            }
            Stream::Removed => {
                let mut next = self.state.clone();
                if let Some(m) = next.managed.as_mut().filter(|m| m.mode == Stored::Managed) {
                    m.mode = Stored::Revoked;
                    self.commit(next)?;
                    self.event(uptime, "Removed in Politburo");
                }
            }
            Stream::Config | Stream::Displays | Stream::Content => {
                self.join_bridge(uptime)?;
                let accepted = match stream {
                    Stream::Config => self.central_config(&record, uptime),
                    Stream::Displays => self.central_displays(&record, uptime),
                    _ => return self.central_content(&record, uptime),
                };
                self.intake_changed(utc);
                accepted?;
            }
            Stream::Rejected => {
                for id in record.as_chunks().0 {
                    self.reject_pairing(&DeviceId(*id).to_string(), None, uptime)?;
                }
            }
            Stream::RejectedBond => {
                for entry in record.as_chunks::<14>().0 {
                    let (&id, mark) = entry.split_first_chunk::<6>().ok_or(Error::Malformed)?;
                    let mark = mark.try_into().map_err(|_| Error::Malformed)?;
                    self.reject_pairing(&DeviceId(id).to_string(), Some(central::PairingMark(mark)), uptime)?;
                }
            }
            Stream::Command => self.central_command(&record, uptime, utc)?,
            Stream::Politburo => {
                let (pin, url) = record.split_first_chunk::<32>().ok_or(Error::Malformed)?;
                let url = str::from_utf8(url).map_err(|_| Error::Malformed)?;
                crate::managed::device_url(url)?;
                self.join_bridge(uptime)?;
                let mut next = self.state.clone();
                if let Some(m) = next.managed.as_mut() {
                    (m.url, m.pin) = (url.into(), Some(Fingerprint(*pin)));
                }
                self.commit(next)?;
            }
            Stream::Backup => {
                let (&stored, archive) = record.split_first().ok_or(Error::Malformed)?;
                self.backup_told(stored != 0, archive.try_into().map_err(|_| Error::Malformed)?, uptime)?;
                self.reports.backup.clear();
            }
        }
        Ok(())
    }

    /// Remote relay: see whether a backup is due. Call it every few seconds.
    pub fn check_radio_backup(&mut self, uptime: u64) {
        self.reports.backup = self.backup_parts(uptime);
    }

    /// Politburo manages this relay from now on, through the bridge.
    fn join_bridge(&mut self, uptime: u64) -> Result<()> {
        if self.via_bridge() && self.mode() == Mode::Managed {
            return Ok(());
        }
        let mut next = self.state.clone();
        next.managed = Some(Managed::new(String::new(), None, None));
        self.commit(next)?;
        self.attempt = None;
        self.event(uptime, "Managed by Politburo over LoRa");
        Ok(())
    }

    /// Politburo no longer manages this relay through a bridge. The content stays.
    pub(crate) fn leave_bridge(&mut self, uptime: u64) -> Result<()> {
        if self.via_bridge() {
            self.end_management(uptime)?;
        }
        Ok(())
    }

    /// Everything a remote relay has to report, but for command reports.
    fn reports(&mut self, address: Option<std::net::Ipv4Addr>, utc_ms: Option<u64>) -> Vec<Report> {
        let mut reports: Vec<Report> = Vec::new();
        let mut add = |topic: &str, payload: Vec<u8>, urgent: Option<Vec<u8>>| {
            reports.push(Report {
                topic: topic.into(),
                urgent: digest(urgent.as_ref().unwrap_or(&payload)),
                payload,
            });
        };
        let details = RemoteDetails {
            model: crate::MODEL.into(),
            firmware: crate::VERSION.into(),
            build: self.build.clone(),
            import: central::Import {
                // Its Wi-Fi stays its own.
                wifi: Vec::new(),
                ..self.import()
            },
        };
        if let Ok(details) = central::encode(&details) {
            add(DETAILS, details, None);
        }
        if !self.via_bridge() {
            return reports;
        }
        if let Some(report) = self.managed_acceptance() {
            add("reported", report, None);
        }
        if let Ok(report) = self.config_reported(utc_ms, None) {
            add("config/reported", report, None);
        }
        // The bridge adds what changes all the time.
        if let Ok(status) = self.managed_status(0, None, None, address, [0; 3]) {
            add(STATUS, status, None);
        }
        if let Ok(pairings) = serde_json::to_vec(&self.pending_pairings()) {
            add(PAIRINGS, pairings, None);
        }
        for (display, status) in self.take_display_statuses(true) {
            // An ordinary check-in can wait for the next regular exchange.
            let urgent = central::decode::<DisplayStatus>(&status).ok().and_then(|status| {
                let lasting = DisplayStatus {
                    observed_ms: None,
                    battery_mv: None,
                    rssi_dbm: None,
                    ..status
                };
                serde_json::to_vec(&lasting).ok()
            });
            add(&format!("display/{display}/status"), status, urgent);
        }
        for (index, part) in self.reports.backup.iter().enumerate() {
            add(&format!("{BACKUP}{index}"), part.clone(), None);
        }
        reports
    }

    /// The bridge asked. `fresh` begins a session, in which it knows nothing; `taken` says that it has what was offered
    /// last. Returns whether there is anything to report.
    pub fn reports_checked(
        &mut self,
        (fresh, taken): (bool, bool),
        address: Option<std::net::Ipv4Addr>,
        utc_ms: Option<u64>,
    ) -> bool {
        let r = &mut self.reports;
        if fresh {
            r.told.clear();
        } else if taken {
            r.told.extend(std::mem::take(&mut r.offered));
            r.live.drain(..r.offered_live.min(r.live.len()));
        }
        r.offered.clear();
        r.offered_live = 0;
        self.reports_waiting(address, utc_ms)
    }

    /// Whether the bridge has yet to hear something.
    pub fn reports_waiting(&mut self, address: Option<std::net::Ipv4Addr>, utc_ms: Option<u64>) -> bool {
        self.collect_live(utc_ms);
        let reports = self.reports(address, utc_ms);
        !self.reports.live.is_empty()
            || reports.iter().any(|r| {
                self.reports
                    .told
                    .get(&r.topic)
                    .is_none_or(|told| told.0 != digest(&r.payload))
            })
    }

    /// Whether the bridge should hear something before it asks by itself.
    pub fn reports_urgent(&mut self, address: Option<std::net::Ipv4Addr>, utc_ms: Option<u64>) -> bool {
        self.collect_live(utc_ms);
        let reports = self.reports(address, utc_ms);
        let r = &self.reports;
        let known = |topic: &str| {
            let offered = r.offered.iter().find(|(t, _)| t == topic).map(|(_, digests)| digests);
            offered.or_else(|| r.told.get(topic))
        };
        r.live.len() > r.offered_live
            || reports
                .iter()
                // A backup can wait for the next regular exchange.
                .filter(|report| !report.topic.starts_with(BACKUP))
                .any(|report| known(&report.topic).is_none_or(|known| known.1 != report.urgent))
    }

    fn collect_live(&mut self, utc_ms: Option<u64>) {
        let live = self.take_command_reports(utc_ms);
        self.reports.live.extend(live);
    }

    /// Reports the bridge does not have, as many as fit, and whether others are waiting.
    pub fn reports_bundle(&mut self, address: Option<std::net::Ipv4Addr>, utc_ms: Option<u64>) -> (Vec<u8>, bool) {
        self.collect_live(utc_ms);
        let reports = self.reports(address, utc_ms);
        let r = &mut self.reports;
        r.offered.clear();
        r.offered_live = 0;
        let (mut bundle, mut more) = (Vec::new(), false);
        let mut fits = |bundle: &Vec<u8>, payload: &[u8]| {
            let fits = bundle.is_empty() || bundle.len() + payload.len() <= BUNDLE_BYTES;
            more |= !fits;
            fits
        };
        for report in &r.live {
            if !fits(&bundle, report) {
                break;
            }
            add_to_bundle(&mut bundle, COMMAND_REPORT, report);
            r.offered_live += 1;
        }
        for report in reports {
            let digests = (digest(&report.payload), report.urgent);
            if r.told.get(&report.topic).is_none_or(|told| told.0 != digests.0) && fits(&bundle, &report.payload) {
                add_to_bundle(&mut bundle, &report.topic, &report.payload);
                r.offered.push((report.topic, digests));
            }
        }
        (bundle, more)
    }
}

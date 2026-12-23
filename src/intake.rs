// SPDX-License-Identifier: MIT
//! Managed intake: central content and the approved display list from Politburo's retained topics, and the relay's
//! acceptance reports ([MQTT managed pilot](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md)).
//! Content keeps the relay's own local revision for the BLE link; the central revision is recorded beside it and
//! acknowledged on `relay/R/reported`. Settings and the display list are separate revision streams, accepted with
//! `state::stream` and reported on `relay/R/config/reported`.
use crate::{
    Error, Relay, Result, Store, guard_json,
    managed::{Stream, WIFI_TRIAL_S},
    settings::{Profile, Token},
};
use hopaganda_proto::{
    self as wire, Content, Message, Report, ReportResult, Target,
    managed::{self, Accepted, ConfigReported, Fingerprint, Refusal, Refused, RelayConfig, RelayDisplays, WifiSource},
    state::{self, Decision},
};
use serde_json::Value;

/// What the relay reports beside its durable acceptance, in RAM: the latest refused revision per stream, until a
/// later one is accepted, and when the report last changed. A retained record refused before a restart is refused
/// again when the broker delivers it at subscribe.
#[derive(Default)]
pub struct Intake {
    settings: Option<Refused>,
    displays: Option<Refused>,
    changed_ms: Option<u64>,
    /// `config/reported` changed and is not published yet.
    pub report_pending: bool,
    /// Accepted settings need a restart: Wi-Fi profiles, hostname or NTP server changed. The device layer publishes
    /// the reports, says it goes offline and restarts.
    pub restart_wanted: bool,
    /// The stored Wi-Fi set takes effect at the next start, so its trial has not begun.
    pub(crate) wifi_waits: bool,
}

impl<S: Store> Relay<S> {
    /// A publication on one of a managed relay's topics under `root`. An empty payload, a cleared retained message,
    /// is ignored.
    pub fn managed_input(
        &mut self,
        root: &str,
        topic: &str,
        payload: &[u8],
        uptime: u64,
        utc: Option<u64>,
    ) -> Result<()> {
        if !self.managed() {
            return Err(Error::Target);
        }
        let below = topic.strip_prefix(root).and_then(|t| t.strip_prefix('/'));
        if below.is_some_and(|topic| self.remote_input(topic, payload, uptime, utc)) {
            return Ok(());
        }
        let prefix = format!("{root}/relay/{}/", self.id);
        let suffix = topic.strip_prefix(&prefix).ok_or(Error::Target)?;
        if !["set", "config", "displays", "command"].contains(&suffix) {
            return Err(Error::Target);
        }
        if payload.is_empty() {
            return Ok(());
        }
        if payload.len() > managed::MAX_BODY_BYTES {
            return Err(Error::TooLarge);
        }
        match suffix {
            "set" => self.central_content(payload, uptime),
            "command" => self.central_command(payload, uptime, utc),
            "displays" => {
                let changed = self.central_displays(payload, uptime);
                self.intake_changed(utc);
                changed
            }
            _ => {
                let changed = self.central_config(payload, uptime);
                self.intake_changed(utc);
                changed
            }
        }
    }

    pub(crate) fn intake_changed(&mut self, utc: Option<u64>) {
        self.intake.changed_ms = utc.map(|s| s * 1000);
        self.intake.report_pending = true;
    }

    pub(crate) fn central_content(&mut self, payload: &[u8], uptime: u64) -> Result<()> {
        let incoming = match wire::decode_content(payload, Target::Relay(self.id)) {
            Ok(content) => content,
            Err(e) => {
                self.event(uptime, format!("Content from Politburo refused: {e:?}"));
                return Err(e.into());
            }
        };
        let held = self.state.managed.as_ref().and_then(|m| m.content);
        let decision = match held {
            None => Ok(Decision::Replace),
            Some(revision) => state::managed(
                &Content {
                    target: Target::Relay(self.id),
                    revision,
                    issued_at: self.state.issued_at,
                    operation: self.state.directive.clone(),
                },
                &incoming,
            ),
        };
        match decision {
            Ok(Decision::Replace) => {
                let mut next = self.state.clone();
                next.directive = incoming.operation.into_owned();
                next.revision = next.revision.checked_add(1).ok_or(Error::Version)?;
                next.issued_at = incoming.issued_at;
                if let Some(m) = next.managed.as_mut() {
                    m.content = Some(incoming.revision);
                }
                self.commit(next)?;
                self.content_changed = true;
                self.report_pending = true;
                self.event(
                    uptime,
                    format!("Content from Politburo stored, its revision {}", incoming.revision),
                );
                Ok(())
            }
            Ok(Decision::Unchanged) => {
                self.report_pending = true;
                Ok(())
            }
            Ok(Decision::Ignore) => Ok(()),
            Err(e) => {
                self.event(uptime, "Politburo's content refused: revision conflict");
                Err(e.into())
            }
        }
    }

    /// Why a record that did not decode is refused, if it names a revision to refuse: another relay or version is
    /// the wrong target, anything else invalid.
    fn refusal(&self, payload: &[u8]) -> Option<Refused> {
        guard_json(payload, true).ok()?;
        let value: Value = serde_json::from_slice(payload).ok()?;
        let revision = value.get("revision")?.as_u64().filter(|r| *r > 0)?;
        let ours = value.get("relay").and_then(Value::as_str) == Some(self.id.to_string().as_str())
            && value.get("v").and_then(Value::as_u64) == Some(u64::from(managed::VERSION));
        let reason = if ours { Refusal::Invalid } else { Refusal::WrongTarget };
        Some(Refused { revision, reason })
    }

    pub(crate) fn central_displays(&mut self, payload: &[u8], uptime: u64) -> Result<()> {
        let record = match guard_json(payload, true).and_then(|_| Ok(managed::decode::<RelayDisplays>(payload)?)) {
            Ok(record) if record.relay == self.id => record,
            Ok(record) => {
                self.intake.displays = Some(Refused {
                    revision: record.revision,
                    reason: Refusal::WrongTarget,
                });
                self.event(uptime, "Politburo's display list refused: another relay");
                return Err(Error::Target);
            }
            Err(e) => {
                self.intake.displays = self.refusal(payload).or(self.intake.displays);
                self.event(uptime, "Politburo's display list refused: invalid");
                return Err(e);
            }
        };
        let digest = self.store.digest(payload)?;
        let held = self.state.managed.as_ref().and_then(|m| m.displays);
        match state::stream(
            held.map(|s| s.revision),
            record.revision,
            held.is_some_and(|s| s.digest.0 == digest),
        ) {
            Ok(Decision::Replace) => {
                let mut next = self.state.clone();
                if let Some(m) = next.managed.as_mut() {
                    m.displays = Some(Stream {
                        revision: record.revision,
                        digest: Fingerprint(digest),
                    });
                    m.approved = record.displays;
                }
                if let Err(e) = self.commit(next) {
                    self.intake.displays = Some(Refused {
                        revision: record.revision,
                        reason: Refusal::Storage,
                    });
                    self.event(uptime, "Politburo's display list could not be stored");
                    return Err(e);
                }
                self.intake.displays = None;
                self.name_displays();
                let count = self.state.managed.as_ref().map_or(0, |m| m.approved.len());
                self.event(uptime, format!("Display list from Politburo stored, {count} approved"));
                Ok(())
            }
            Ok(Decision::Unchanged | Decision::Ignore) => Ok(()),
            Err(e) => {
                self.intake.displays = Some(Refused {
                    revision: record.revision,
                    reason: Refusal::RevisionConflict,
                });
                self.event(uptime, "Politburo's display list refused: revision conflict");
                Err(e.into())
            }
        }
    }

    fn refuse_settings(&mut self, revision: u64, reason: Refusal, uptime: u64, event: &'static str) {
        self.intake.settings = Some(Refused { revision, reason });
        self.event(uptime, event);
    }

    pub(crate) fn central_config(&mut self, payload: &[u8], uptime: u64) -> Result<()> {
        let mut record = match guard_json(payload, true).and_then(|_| Ok(managed::decode::<RelayConfig>(payload)?)) {
            Ok(record) if record.relay == self.id => record,
            Ok(record) => {
                let event = "Politburo's settings refused: another relay";
                self.refuse_settings(record.revision, Refusal::WrongTarget, uptime, event);
                return Err(Error::Target);
            }
            Err(e) => {
                self.intake.settings = self.refusal(payload).or(self.intake.settings);
                self.event(uptime, "Politburo's settings refused: invalid");
                return Err(e);
            }
        };
        let digest = self.store.digest(payload)?;
        let held = self.state.managed.as_ref().and_then(|m| m.settings);
        match state::stream(
            held.map(|s| s.revision),
            record.revision,
            held.is_some_and(|s| s.digest.0 == digest),
        ) {
            Ok(Decision::Replace) => {}
            Ok(Decision::Unchanged | Decision::Ignore) => return Ok(()),
            Err(e) => {
                let event = "Politburo's settings refused: revision conflict";
                self.refuse_settings(record.revision, Refusal::RevisionConflict, uptime, event);
                return Err(e.into());
            }
        }
        if record.relay_settings.wifi_local {
            // A remote relay keeps its own profiles, and its displays get them.
            record.relay_settings.wifi = self.state.settings.profiles.iter().map(Profile::managed).collect();
        }
        let central = &record.relay_settings;
        let mut next = self.state.clone();
        let s = &mut next.settings;
        let before = (s.hostname.clone(), s.ntp.clone());
        s.time_zone = central.time_zone.clone();
        s.hostname = central.hostname.clone();
        s.ntp = central.ntp.clone();
        s.oled_timeout = central.oled_timeout_s;
        s.admin_token = central.admin_token.map_or_else(Token::default, Token::Hash);
        // Every display's record: the defaults, the relay's WPA-Personal profiles and, per display, its name.
        s.display = record.display_record("").completed();
        // Display firmware comes from Politburo by digest: no local package URL.
        let package_url = !s.display_firmware_url.is_empty();
        s.display_firmware_url.clear();
        s.display_firmware_offer = false;
        s.display_firmware_force = false;
        let profiles: Vec<Profile> = central.wifi.iter().map(Profile::from_managed).collect();
        let wifi_changed = profiles != s.profiles;
        let previous: Vec<_> = s.profiles.iter().map(Profile::managed).collect();
        s.profiles = profiles;
        let restart = wifi_changed || before != (s.hostname.clone(), s.ntp.clone());
        // Every approved display's record, with its name, must fit the BLE link, as Politburo checks before publishing.
        let names = next
            .managed
            .iter()
            .flat_map(|m| m.approved.iter().map(|a| a.name.as_str()));
        let fits = std::iter::once("")
            .chain(names)
            .all(|n| record.display_record(n).encode_completed().is_ok());
        if !fits || next.settings.validate().is_err() {
            let event = "Politburo's settings refused: invalid for this relay";
            self.refuse_settings(record.revision, Refusal::Invalid, uptime, event);
            return Err(Error::Settings);
        }
        let package_changed = next.managed.as_ref().and_then(|m| m.display_firmware) != central.display_firmware;
        if let Some(m) = next.managed.as_mut() {
            m.settings = Some(Stream {
                revision: record.revision,
                digest: Fingerprint(digest),
            });
            m.heartbeat_s = Some(central.heartbeat_s);
            m.telemetry_s = Some(central.telemetry_s);
            m.display_firmware = central.display_firmware;
            m.relay_firmware = central.relay_firmware;
            m.downloads = central.downloads.clone();
            // The despot adopted or replaced a local repair. A new set goes on trial against the last working one,
            // kept from before any trial still running.
            m.wifi = WifiSource::Central;
            m.wifi_failed = false;
            if wifi_changed && m.wifi_previous.is_none() && !previous.is_empty() {
                m.wifi_previous = Some(previous);
            }
        }
        if let Err(e) = self.commit(next) {
            self.refuse_settings(
                record.revision,
                Refusal::Storage,
                uptime,
                "Politburo's settings could not be stored",
            );
            return Err(e);
        }
        self.intake.settings = None;
        if package_url {
            self.display_firmware_url_changed();
        }
        // A new central package replaces the held one: fetched at once.
        if package_changed {
            self.drop_display_firmware();
        }
        self.intake.restart_wanted |= restart;
        self.intake.wifi_waits |= wifi_changed;
        let mut event = String::from("Settings from Politburo stored");
        if wifi_changed {
            event += ", with other Wi-Fi networks";
        }
        if restart {
            event += "; restarting for them";
        }
        self.event(uptime, event);
        Ok(())
    }

    /// The managed broker session is up: a Wi-Fi set on trial works and becomes the last working set.
    pub fn wifi_works(&mut self, uptime: u64) {
        if self.intake.wifi_waits {
            return;
        }
        let mut next = self.state.clone();
        let Some(m) = next.managed.as_mut().filter(|m| m.wifi_previous.is_some()) else {
            return;
        };
        m.wifi_previous = None;
        m.wifi_before = WifiSource::Central;
        let event = match m.wifi {
            WifiSource::Override => "The local Wi-Fi override reached Politburo and stays",
            _ => "Politburo's Wi-Fi works",
        };
        if self.commit(next).is_ok() {
            self.event(uptime, event);
        }
    }

    /// Whether to restart on the last working Wi-Fi: a set on trial has not reached the broker within
    /// [`WIFI_TRIAL_S`] of starting. Switches the profiles back. After a central set it reports `reverted`, after a
    /// local override what it reported before.
    pub fn wifi_revert_due(&mut self, uptime: u64) -> bool {
        if uptime < WIFI_TRIAL_S || self.intake.wifi_waits || !self.managed() {
            return false;
        }
        let mut next = self.state.clone();
        let Some(m) = next.managed.as_mut() else {
            return false;
        };
        let Some(previous) = m.wifi_previous.take() else {
            return false;
        };
        m.wifi_failed = m.wifi == WifiSource::Override;
        let before = std::mem::take(&mut m.wifi_before);
        let event = if m.wifi_failed {
            m.wifi = before;
            "The local Wi-Fi override did not reach Politburo; back on the networks before it"
        } else {
            m.wifi = WifiSource::Reverted;
            "Politburo's Wi-Fi did not reach the broker; reverted"
        };
        next.settings.profiles = previous.iter().map(Profile::from_managed).collect();
        if self.commit(next).is_err() {
            return false;
        }
        self.event(uptime, event);
        self.intake.wifi_waits = true;
        self.intake.changed_ms = None;
        self.intake.report_pending = true;
        true
    }

    /// Politburo's Wi-Fi or a local override of it, for the page. Null where the networks are the relay's own.
    pub(crate) fn wifi_json(&self) -> serde_json::Value {
        let m = self.state.managed.as_ref();
        m.filter(|_| self.managed() && !self.via_bridge()).map_or_else(
            || serde_json::Value::Null,
            |m| serde_json::json!({"source":m.wifi,"trial":m.wifi_previous.is_some(),"failed":m.wifi_failed}),
        )
    }

    /// `relay/R/reported`: the central content revision the relay durably holds.
    pub fn managed_acceptance(&self) -> Option<Vec<u8>> {
        let revision = self.state.managed.as_ref()?.content?;
        wire::encode(&Message::Report(Report {
            relay: self.id,
            target: Target::Relay(self.id),
            revision,
            result: ReportResult::Accepted,
        }))
        .ok()
    }

    /// `relay/R/config/reported`. `now_ms` dates a report that has not changed since the relay started; `ssid` is
    /// the network the relay is joined to.
    pub fn config_reported(&mut self, now_ms: Option<u64>, ssid: Option<String>) -> Result<Vec<u8>> {
        let m = self.state.managed.as_ref().ok_or(Error::NotFound)?;
        let accepted = |stream: Option<Stream>, refused: Option<Refused>| Accepted {
            revision: stream.map(|s| s.revision),
            // A refusal stands until a later revision is accepted; a conflict is at the accepted revision itself.
            refused: refused.filter(|r| stream.is_none_or(|s| r.revision >= s.revision)),
        };
        let report = ConfigReported {
            v: managed::VERSION,
            relay: self.id,
            observed_ms: self.intake.changed_ms.or(now_ms),
            settings: accepted(m.settings, self.intake.settings),
            displays: accepted(m.displays, self.intake.displays),
            wifi: m.wifi,
            ssid: ssid.filter(|s| !s.is_empty() && s.len() <= 32),
        };
        self.intake.changed_ms = report.observed_ms;
        managed::encode(&report).map_err(|_| Error::Malformed)
    }
}

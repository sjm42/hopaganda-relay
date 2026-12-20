// SPDX-License-Identifier: MIT
//! Managed intake: central content and the approved display list from Politburo's retained topics, and the relay's
//! acceptance reports ([MQTT managed pilot](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md)).
//! Content keeps the relay's own local revision for the BLE link; the central revision is recorded beside it and
//! acknowledged on `relay/R/reported`. Settings and the display list are separate revision streams, accepted with
//! `state::stream` and reported on `relay/R/config/reported`.
use crate::{Error, Relay, Result, Store, guard_json, managed::Stream};
use hopaganda_proto::{
    self as wire, Content, Message, Report, ReportResult, Target,
    managed::{self, Accepted, ConfigReported, Fingerprint, Refusal, Refused, RelayDisplays, WifiSource},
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
        let prefix = format!("{root}/relay/{}/", self.id);
        let suffix = topic.strip_prefix(&prefix).ok_or(Error::Target)?;
        if !["set", "config", "displays"].contains(&suffix) {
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
            "displays" => {
                let changed = self.central_displays(payload, uptime);
                self.intake_changed(utc);
                changed
            }
            _ => {
                self.event(uptime, "Central settings received; applying them comes later");
                Ok(())
            }
        }
    }

    fn intake_changed(&mut self, utc: Option<u64>) {
        self.intake.changed_ms = utc.map(|s| s * 1000);
        self.intake.report_pending = true;
    }

    fn central_content(&mut self, payload: &[u8], uptime: u64) -> Result<()> {
        let incoming = match wire::decode_content(payload, Target::Relay(self.id)) {
            Ok(content) => content,
            Err(e) => {
                self.event(uptime, "Central content refused");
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
                self.event(uptime, "Central content persisted");
                Ok(())
            }
            Ok(Decision::Unchanged) => {
                self.report_pending = true;
                Ok(())
            }
            Ok(Decision::Ignore) => Ok(()),
            Err(e) => {
                self.event(uptime, "Central content refused: revision conflict");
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

    fn central_displays(&mut self, payload: &[u8], uptime: u64) -> Result<()> {
        let record = match guard_json(payload, true).and_then(|_| Ok(managed::decode::<RelayDisplays>(payload)?)) {
            Ok(record) if record.relay == self.id => record,
            Ok(record) => {
                self.intake.displays = Some(Refused {
                    revision: record.revision,
                    reason: Refusal::WrongTarget,
                });
                self.event(uptime, "Central display list refused: another relay");
                return Err(Error::Target);
            }
            Err(e) => {
                self.intake.displays = self.refusal(payload).or(self.intake.displays);
                self.event(uptime, "Central display list refused: invalid");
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
                    self.event(uptime, "Central display list could not be stored");
                    return Err(e);
                }
                self.intake.displays = None;
                self.name_displays();
                self.event(uptime, "Central display list accepted");
                Ok(())
            }
            Ok(Decision::Unchanged | Decision::Ignore) => Ok(()),
            Err(e) => {
                self.intake.displays = Some(Refused {
                    revision: record.revision,
                    reason: Refusal::RevisionConflict,
                });
                self.event(uptime, "Central display list refused: revision conflict");
                Err(e.into())
            }
        }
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
            wifi: WifiSource::Central,
            ssid: ssid.filter(|s| !s.is_empty() && s.len() <= 32),
        };
        self.intake.changed_ms = report.observed_ms;
        managed::encode(&report).map_err(|_| Error::Malformed)
    }
}

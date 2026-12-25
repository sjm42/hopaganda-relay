// SPDX-License-Identifier: MIT
//! Requests a managed relay makes on its own to Politburo's device listener: display pairings awaiting approval
//! (`POST /device/v1/displays/pending`) and the full backup (`PUT /device/v1/backup`). The device runs one request
//! at a time off the relay lock and hands the answer back.
use crate::{
    Relay, Result, Store,
    managed::{self, Mode, Outcome},
};
use hopaganda_proto::managed::{
    Decision, ErrorCode, ErrorReply, PairingReply, PairingRequest, RevisionCheck, RevisionReply, Standing,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// How long the archive must stay unchanged before it is sent, so a burst of edits makes one upload.
pub const SETTLE_S: u64 = 60;
/// The same over LoRa, where a backup takes half a minute of airtime.
pub const RADIO_SETTLE_S: u64 = 900;
/// Archive bytes in one report to the bridge. Even incompressible ones fit a LoRa transfer.
const RADIO_PART: usize = 4000;

/// The upload state. In RAM, except the acknowledged digest, which the store keeps apart from the record it
/// describes: kept in the record, every acknowledgement would change the archive.
#[derive(Default)]
pub struct Uploads {
    /// The newest archive's digest and the uptime since which it has been unchanged.
    seen: Option<([u8; 32], u64)>,
    /// The digest Politburo last acknowledged, read from the store on first use.
    acked: Option<Option<[u8; 32]>>,
    /// An archive Politburo refused as it is. It is not sent again until it changes.
    refused: Option<[u8; 32]>,
    failures: u32,
    retry_at: u64,
    /// The last result, for the admin page.
    last: Option<(u64, String)>,
    /// Pairing requests Politburo answered or refused since the broker last connected, by display ID. A display is
    /// submitted again when its request changes, and every pending one after a reconnect.
    paired: BTreeMap<String, PairingRequest>,
    pairing_failures: u32,
    pairing_retry_at: u64,
    /// Politburo's answer to this run's revision check; checked once per run, hourly while fenced.
    standing: Option<Standing>,
    revision_failures: u32,
    revision_at: u64,
}

/// How often a fenced relay asks again.
pub const FENCED_RECHECK_S: u64 = 3600;

/// One revision check, to run off the relay lock.
pub struct Revisions {
    pub to: Listener,
    pub body: Vec<u8>,
}

/// Where and as whom to reach Politburo's device listener.
pub struct Listener {
    pub host: String,
    pub port: u16,
    pub pin: [u8; 32],
    pub token: String,
}

/// One pairing submission, to run off the relay lock.
pub struct Pairing {
    pub to: Listener,
    pub request: PairingRequest,
    pub body: Vec<u8>,
}

/// One backup upload, to run off the relay lock.
pub struct Upload {
    pub to: Listener,
    pub bytes: Vec<u8>,
    pub digest: [u8; 32],
}

impl Upload {
    /// The `Content-Digest` header value (RFC 9530).
    pub fn content_digest(&self) -> String {
        content_digest(&self.digest)
    }
}

pub(crate) fn content_digest(digest: &[u8; 32]) -> String {
    format!("sha-256=:{}:", base64(digest))
}

impl<S: Store> Relay<S> {
    /// The upload to run now, if any: managed, the archive changed from what Politburo holds and has settled, and no
    /// backoff is running.
    pub fn backup_due(&mut self, uptime: u64) -> Option<Upload> {
        if uptime < self.uploads.retry_at {
            return None;
        }
        let to = self.listener()?;
        let (bytes, digest) = self.settled_backup(uptime, SETTLE_S)?;
        Some(Upload { to, bytes, digest })
    }

    /// The archive and its digest if Politburo has yet to get it and it has not changed for `settle_s`.
    fn settled_backup(&mut self, uptime: u64, settle_s: u64) -> Option<(Vec<u8>, [u8; 32])> {
        let bytes = self.backup().ok()?;
        let digest = self.store.digest(&bytes).ok()?;
        let settled = match self.uploads.seen {
            Some((seen, since)) if seen == digest => uptime >= since + settle_s,
            _ => {
                self.uploads.seen = Some((digest, uptime));
                false
            }
        };
        self.uploads.acked.get_or_insert_with(|| self.store.uploaded_backup());
        (settled && !self.backup_settled(&digest)).then_some((bytes, digest))
    }

    /// Whether Politburo has stored or refused the archive with this digest.
    pub(crate) fn backup_settled(&self, digest: &[u8; 32]) -> bool {
        let acked = self.uploads.acked.unwrap_or_else(|| self.store.uploaded_backup());
        acked.as_ref() == Some(digest) || self.uploads.refused.as_ref() == Some(digest)
    }

    /// Whether `record` is the digest of the outcome this relay was told last: 1 or 0, then the archive's digest.
    pub(crate) fn backup_outcome_held(&self, record: &crate::lora::Digest) -> bool {
        let acked = self.uploads.acked.unwrap_or_else(|| self.store.uploaded_backup());
        let told = [(1, acked), (0, self.uploads.refused)];
        told.into_iter()
            .filter_map(|(stored, archive)| Some([&[stored][..], &archive?].concat()))
            .any(|told| crate::lora::digest(&told) == *record)
    }

    /// Remote relay: what became of the archive with this digest, from the bridge.
    pub(crate) fn backup_told(&mut self, stored: bool, digest: [u8; 32], uptime: u64) -> Result<()> {
        let text = if stored {
            self.store.set_uploaded_backup(digest)?;
            self.uploads.acked = Some(Some(digest));
            self.event(uptime, "Backup sent to Politburo");
            "Politburo has the backup"
        } else {
            self.uploads.refused = Some(digest);
            "Politburo refused the backup; it is sent again after the next change"
        };
        self.uploads.last = Some((uptime, text.into()));
        Ok(())
    }

    /// Remote relay: the parts of a backup that is due, for the bridge to put together: the archive's digest, how many
    /// parts it has, and the bytes. None while Politburo has the current one.
    pub(crate) fn backup_parts(&mut self, uptime: u64) -> Vec<Vec<u8>> {
        if !self.via_bridge() || self.mode() != Mode::Managed {
            return Vec::new();
        }
        let Some((bytes, digest)) = self.settled_backup(uptime, RADIO_SETTLE_S) else {
            return Vec::new();
        };
        let parts = bytes.chunks(RADIO_PART);
        let Ok(count) = u8::try_from(parts.len()) else {
            return Vec::new();
        };
        parts.map(|part| [&digest[..], &[count], part].concat()).collect()
    }

    /// A managed relay's device listener and token.
    pub(crate) fn listener(&self) -> Option<Listener> {
        if self.mode() != Mode::Managed {
            return None;
        }
        let m = self.state.managed.as_ref()?;
        let (host, port) = managed::device_url(&m.url).ok()?;
        Some(Listener {
            host,
            port,
            pin: m.pin?.0,
            token: m.credentials.as_ref()?.device_token.as_str().to_owned(),
        })
    }

    /// Where and as whom to fetch firmware: a remote relay has a token for that alone.
    pub(crate) fn download_listener(&self) -> Option<Listener> {
        if !self.via_bridge() {
            return self.listener();
        }
        let m = self.state.managed.as_ref().filter(|_| self.mode() == Mode::Managed)?;
        let (host, port) = managed::device_url(&m.url).ok()?;
        Some(Listener {
            host,
            port,
            pin: m.pin?.0,
            token: m.downloads.as_ref()?.token.as_str().to_owned(),
        })
    }

    /// The next display to submit for approval, if any and no backoff is running.
    pub fn pairing_due(&mut self, uptime: u64) -> Option<Pairing> {
        if uptime < self.uploads.pairing_retry_at {
            return None;
        }
        let to = self.listener()?;
        let request = self
            .pending_pairings()
            .into_iter()
            .find(|p| self.uploads.paired.get(&p.display.to_string()) != Some(p))?;
        let body = hopaganda_proto::managed::encode(&request).ok()?;
        Some(Pairing { to, request, body })
    }

    /// Record Politburo's answer to a pairing submission and say what happened, for the console. The reply is
    /// advisory: approval comes with the display list. A rejection removes the pairing at the display's next
    /// check-in.
    pub fn pairing_answer(&mut self, job: &Pairing, outcome: Outcome, uptime: u64) -> String {
        let id = job.request.display.to_string();
        let reply = match &outcome {
            Outcome::Answer { status: 200, body, .. } => hopaganda_proto::managed::decode::<PairingReply>(body).ok(),
            _ => None,
        };
        if let Some(reply) = reply {
            self.uploads.paired.insert(id.clone(), job.request.clone());
            self.uploads.pairing_failures = 0;
            return match reply.state {
                Decision::Pending => "awaiting approval in Politburo".into(),
                Decision::Approved => "approved in Politburo; waiting for the display list".into(),
                Decision::Rejected => match self.reject_pairing(&id, job.request.bond, uptime) {
                    Ok(()) => "rejected in Politburo; removing it at its next check-in".into(),
                    Err(_) => {
                        // Not stored: asking again gets the same answer and another attempt.
                        self.uploads.paired.remove(&id);
                        "rejected in Politburo, but the removal was not stored".into()
                    }
                },
            };
        }
        let (reason, retry_after_s) = match outcome {
            Outcome::Answer {
                status,
                body,
                retry_after_s,
                ..
            } => {
                let code = hopaganda_proto::managed::decode::<ErrorReply>(&body)
                    .ok()
                    .map(|e| e.error);
                if code == Some(ErrorCode::Invalid) {
                    // The same request would be refused again.
                    self.uploads.paired.insert(id, job.request.clone());
                    return format!("Politburo refused the request ({status} invalid)");
                }
                let name = code.map_or_else(|| "no error code".into(), code_name);
                (format!("Politburo answered {status} ({name})"), retry_after_s)
            }
            Outcome::Unreachable { reason, .. } => (reason, None),
            Outcome::Broker(_) => ("unexpected answer".into(), None),
        };
        self.uploads.pairing_failures = self.uploads.pairing_failures.saturating_add(1);
        let wait = self.backoff(self.uploads.pairing_failures, retry_after_s);
        self.uploads.pairing_retry_at = uptime + wait;
        format!("{reason}; trying again in {wait} s")
    }

    /// The revision check to run now: once per run while managed, which covers enrollment and a restore (it restarts
    /// the relay), then hourly while Politburo fences the relay.
    pub fn revision_check_due(&mut self, uptime: u64) -> Option<Revisions> {
        if self.uploads.standing == Some(Standing::Current) || uptime < self.uploads.revision_at {
            return None;
        }
        let to = self.listener()?;
        let m = self.state.managed.as_ref()?;
        let check = RevisionCheck {
            content: m.content,
            settings: m.settings.map(|s| s.revision),
            displays: m.displays.map(|s| s.revision),
        };
        let body = hopaganda_proto::managed::encode(&check).ok()?;
        Some(Revisions { to, body })
    }

    /// Record Politburo's answer to the revision check and say what happened, for the console.
    pub fn revision_answer(&mut self, outcome: Outcome, uptime: u64) -> String {
        let (reason, retry_after_s) = match outcome {
            Outcome::Answer { status: 200, body, .. } => {
                match hopaganda_proto::managed::decode::<RevisionReply>(&body) {
                    Ok(reply) => {
                        self.uploads.revision_failures = 0;
                        let was = self.uploads.standing.replace(reply.state);
                        return match reply.state {
                            Standing::Current => "current with Politburo".into(),
                            Standing::Fenced => {
                                self.uploads.revision_at = uptime + FENCED_RECHECK_S;
                                if was != Some(Standing::Fenced) {
                                    self.event(uptime, "Politburo fenced this relay");
                                }
                                "fenced by Politburo: this relay holds newer revisions than Politburo issued; serving \
                                 its cached state and asking again in an hour"
                                    .into()
                            }
                        };
                    }
                    Err(_) => ("unreadable answer".into(), None),
                }
            }
            Outcome::Answer {
                status,
                body,
                retry_after_s,
                ..
            } => {
                let code = hopaganda_proto::managed::decode::<ErrorReply>(&body)
                    .ok()
                    .map(|e| e.error);
                let name = code.map_or_else(|| "no error code".into(), code_name);
                (format!("Politburo answered {status} ({name})"), retry_after_s)
            }
            Outcome::Unreachable { reason, .. } => (reason, None),
            Outcome::Broker(_) => ("unexpected answer".into(), None),
        };
        self.uploads.revision_failures = self.uploads.revision_failures.saturating_add(1);
        let wait = self.backoff(self.uploads.revision_failures, retry_after_s);
        self.uploads.revision_at = uptime + wait;
        format!("{reason}; trying again in {wait} s")
    }

    /// Politburo's standing for this relay, once checked in this run.
    pub(crate) fn standing(&self) -> Option<Standing> {
        self.uploads.standing
    }

    /// The broker session is up again: submit every pending display once more.
    pub fn resubmit_pairings(&mut self) {
        self.uploads.paired.clear();
    }

    /// Record Politburo's answer to an upload and say what happened, for the console.
    pub fn backup_answer(&mut self, upload: &Upload, outcome: Outcome, uptime: u64) -> String {
        let size = upload.bytes.len();
        let text = match outcome {
            Outcome::Answer { status, .. } if matches!(status, 200 | 201) => {
                self.uploads.acked = Some(Some(upload.digest));
                self.uploads.failures = 0;
                self.uploads.retry_at = 0;
                let kept = if self.store.set_uploaded_backup(upload.digest).is_ok() {
                    ""
                } else {
                    "; the acknowledgement was not saved, so it is sent again after a restart"
                };
                let what = if status == 201 { "stored" } else { "already held" };
                self.event(uptime, format!("Politburo {what} the backup, {size} bytes"));
                format!("Politburo {what} the backup, {size} bytes{kept}")
            }
            Outcome::Answer {
                status,
                body,
                retry_after_s,
                ..
            } => {
                let code = hopaganda_proto::managed::decode::<ErrorReply>(&body)
                    .ok()
                    .map(|e| e.error);
                let name = code.map_or_else(|| "no error code".into(), code_name);
                match code {
                    // The same bytes would be refused again.
                    Some(
                        ErrorCode::Invalid
                        | ErrorCode::TooLarge
                        | ErrorCode::DigestMismatch
                        | ErrorCode::IdentityMismatch,
                    ) => {
                        self.uploads.refused = Some(upload.digest);
                        self.uploads.failures = 0;
                        format!(
                            "Politburo refused the backup ({status} {name}); it is sent again after the next change"
                        )
                    }
                    _ => self.backup_retry(uptime, retry_after_s, format!("Politburo answered {status} ({name})")),
                }
            }
            Outcome::Unreachable { reason, .. } => self.backup_retry(uptime, None, reason),
            Outcome::Broker(_) => self.backup_retry(uptime, None, "unexpected answer".into()),
        };
        self.uploads.last = Some((uptime, text.clone()));
        text
    }

    fn backup_retry(&mut self, uptime: u64, retry_after_s: Option<u64>, reason: String) -> String {
        self.uploads.failures = self.uploads.failures.saturating_add(1);
        let wait = self.backoff(self.uploads.failures, retry_after_s);
        self.uploads.retry_at = uptime + wait;
        format!("{reason}; trying again in {wait} s")
    }

    /// Seconds to wait after `failures` failures in a row: 5 s up to 5 min with jitter, longer when Politburo asks.
    pub(crate) fn backoff(&mut self, failures: u32, retry_after_s: Option<u64>) -> u64 {
        let cap = (managed::RETRY_MIN_S << failures.saturating_sub(1).min(6)).min(managed::RETRY_MAX_S);
        let random = u64::from_le_bytes(self.random_bytes::<8>());
        let wait = managed::RETRY_MIN_S + random % (cap - managed::RETRY_MIN_S + 1);
        retry_after_s.map_or(wait, |after| wait.max(after.min(3600)))
    }

    /// The upload state for the admin page.
    pub(crate) fn backup_json(&self) -> Value {
        let current = self.uploads.seen.map(|(d, _)| d);
        json!({
            "held": current.is_some() && self.uploads.acked.flatten() == current,
            "refused": current.is_some() && self.uploads.refused == current,
            "last": self.uploads.last.as_ref().map(|(at, text)| json!({"uptime_s": at, "text": text})),
        })
    }
}

pub(crate) fn code_name(code: ErrorCode) -> String {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

/// Standard base64 with padding, as `Content-Digest` uses.
fn base64(bytes: &[u8]) -> String {
    managed::base64(
        bytes,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
        true,
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_rfc_4648() {
        for (input, output) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(super::base64(input.as_bytes()), output);
        }
    }
}

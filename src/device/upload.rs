// SPDX-License-Identifier: MIT
//! Requests a managed relay makes on its own to Politburo's device listener, when the portable core says one is due:
//! the revision check first, then display pairings, remote relays and the full backup. One at a time, on a task that
//! lives only for the request.
use super::*;
use crate::upload::Listener;

static RUNNING: AtomicBool = AtomicBool::new(false);

/// In internal RAM: recording an answer can write to flash from this task.
const STACK: usize = 12288;

enum Job {
    Revisions(crate::upload::Revisions),
    Pairing(crate::upload::Pairing),
    Remotes(crate::RemotesJob),
    Backup(crate::upload::Upload),
}

/// Whether a request is in flight.
pub(super) fn running() -> bool {
    RUNNING.load(Relaxed)
}

/// Start a request if one is due and none is running. Requests wait for a firmware download to finish, which
/// keeps internal RAM for the download's receive buffers (see `download_quiet`).
pub(super) fn check(d: &Arc<Device>) {
    // Certificates are checked against the clock.
    if RUNNING.load(Relaxed)
        || !d.status.connected.load(Relaxed)
        || utc().is_none()
        || d.fetching_package.load(Relaxed)
        || d.status.ota.load(Relaxed) == 1
    {
        return;
    }
    let now = seconds();
    let Some(job) = d.with(|r| {
        r.revision_check_due(now)
            .map(Job::Revisions)
            .or_else(|| r.pairing_due(now).map(Job::Pairing))
            .or_else(|| r.remotes_due(now).map(Job::Remotes))
            .or_else(|| r.backup_due(now).map(Job::Backup))
    }) else {
        return;
    };
    RUNNING.store(true, Relaxed);
    let task = d.clone();
    let spawned = spawn_task(c"politburo", STACK, StackIn::Internal, move || {
        let mut done = false;
        let mut ask = |to: &Listener, method: &str, path: &str, body: &[u8], digest: Option<&str>| {
            let outcome = send(to, method, path, body, digest);
            done = matches!(outcome, crate::managed::Outcome::Answer { status: 200..=299, .. });
            outcome
        };
        let text = match &job {
            Job::Revisions(c) => {
                let outcome = ask(&c.to, "POST", "/device/v1/revisions", &c.body, None);
                format!("Revisions: {}", task.with(|r| r.revision_answer(outcome, seconds())))
            }
            Job::Pairing(p) => {
                let outcome = ask(&p.to, "POST", "/device/v1/displays/pending", &p.body, None);
                let text = task.with(|r| r.pairing_answer(p, outcome, seconds()));
                let who = &p.request;
                let label = if who.name.is_empty() {
                    who.display.to_string()
                } else {
                    format!("{} ({})", who.name, who.display)
                };
                format!("Pairing: display {label} {text}")
            }
            Job::Remotes(job) => {
                let outcome = ask(&job.to, job.method, &job.path, &job.body, job.digest.as_deref());
                format!(
                    "Remote relays: {}",
                    task.with(|r| r.remotes_answer(job, outcome, seconds()))
                )
            }
            Job::Backup(b) => {
                let digest = b.content_digest();
                let outcome = ask(&b.to, "PUT", "/device/v1/backup", &b.bytes, Some(&digest));
                format!("Backup: {}", task.with(|r| r.backup_answer(b, outcome, seconds())))
            }
        };
        let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
        if done {
            println!("{text}; stack {unused} of {STACK} unused");
        } else {
            warnln!("{text}; stack {unused} of {STACK} unused");
        }
        RUNNING.store(false, Relaxed);
    });
    if spawned.is_err() {
        eprintln!("Politburo: no memory for the request task");
        RUNNING.store(false, Relaxed);
    }
}

fn send(to: &Listener, method: &str, path: &str, body: &[u8], digest: Option<&str>) -> crate::managed::Outcome {
    https::call(&https::Call {
        host: &to.host,
        port: to.port,
        method,
        path,
        pin: Some(to.pin),
        secret: Some(&to.token),
        body: Some(body),
        digest,
    })
}

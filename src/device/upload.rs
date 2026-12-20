// SPDX-License-Identifier: MIT
//! Sends the full backup to Politburo when the portable core says one is due: one upload at a time, on a thread that
//! lives only for the request.
use super::*;

static RUNNING: AtomicBool = AtomicBool::new(false);

/// In internal RAM: recording the acknowledgement writes to flash from this thread.
const STACK: usize = 12288;

/// Start an upload if one is due and none is running.
pub(super) fn check(d: &Arc<Device>) {
    // Certificates are checked against the clock.
    if RUNNING.load(Relaxed) || !d.status.connected.load(Relaxed) || utc().is_none() {
        return;
    }
    let Some(upload) = d.with(|r| r.backup_due(seconds())) else {
        return;
    };
    RUNNING.store(true, Relaxed);
    let task = d.clone();
    let spawned = thread::Builder::new()
        .name("backup".into())
        .stack_size(STACK)
        .spawn(move || {
            let digest = upload.content_digest();
            let outcome = https::call(&https::Call {
                host: &upload.host,
                port: upload.port,
                method: "PUT",
                path: "/device/v1/backup",
                pin: Some(upload.pin),
                secret: Some(&upload.token),
                body: Some(&upload.bytes),
                digest: Some(&digest),
            });
            let text = task.with(|r| r.backup_answer(&upload, outcome, seconds()));
            let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
            println!("Backup: {text}; stack {unused} of {STACK} unused");
            RUNNING.store(false, Relaxed);
        });
    if spawned.is_err() {
        eprintln!("Backup: no memory for the upload thread");
        RUNNING.store(false, Relaxed);
    }
}

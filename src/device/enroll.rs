// SPDX-License-Identifier: MIT
//! Drives an enrollment with Politburo: the portable core says what to do next, this thread does it (device HTTPS,
//! a test broker connection) and reports back. One attempt at a time.
use super::*;
use crate::managed::{Mode, Outcome, Task};
use esp_idf_svc::{
    mqtt::client::{EspMqttClient, EventPayload, MqttClientConfiguration, MqttProtocolVersion},
    tls::X509,
};
use hopaganda_proto::managed::MqttAccess;

static RUNNING: AtomicBool = AtomicBool::new(false);

/// In internal RAM: confirming enrollment writes the relay record to flash from this thread.
const STACK: usize = 12288;

pub(super) fn start(d: Arc<Device>) -> bool {
    if RUNNING.swap(true, Relaxed) {
        // The running driver picks up the new attempt.
        return true;
    }
    let spawned = thread::Builder::new()
        .name("enroll".into())
        .stack_size(STACK)
        .spawn(move || {
            run(&d);
            let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
            println!("Enrollment: driver stopped, stack {unused} of {STACK} unused");
            RUNNING.store(false, Relaxed);
        });
    if spawned.is_err() {
        RUNNING.store(false, Relaxed);
        return false;
    }
    true
}

/// Sleep `s` seconds, or less if the attempt is cancelled or replaced meanwhile.
fn pause(d: &Device, s: u64) {
    for _ in 0..s * 4 {
        if d.with(|r| r.mode()) != Mode::Pending {
            return;
        }
        wait(250);
    }
}

fn run(d: &Arc<Device>) {
    let mut reported = None;
    loop {
        // Certificates are checked against the clock, and the hostname against the address.
        if utc().is_none() || !d.status.connected.load(Relaxed) {
            if d.with(|r| r.mode()) != Mode::Pending {
                return;
            }
            wait(1000);
            continue;
        }
        let Some(next) = d.with(|r| r.enrollment_next(seconds())) else {
            let page = d.with(|r| r.managed_json());
            match page["mode"].as_str() {
                Some("managed") => {
                    println!("Enrollment: confirmed; managed by Politburo at {}", page["url"]);
                    // The broker session moves to the managed credentials.
                    d.broker_changed.store(true, Relaxed);
                }
                _ => println!(
                    "Enrollment: ended ({})",
                    page["enrollment"]["reason"].as_str().unwrap_or("?")
                ),
            }
            return;
        };
        // Full jitter on retries; the poll interval is kept as it is.
        let wait_s = if next.wait_s > crate::managed::POLL_S {
            u64::from(unsafe { sys::esp_random() }) % (next.wait_s + 1)
        } else {
            next.wait_s
        };
        pause(d, wait_s);
        if d.with(|r| r.mode()) != Mode::Pending {
            continue;
        }
        let step = format!("{:?}", core::mem::discriminant(&next.task));
        if reported.as_deref() != Some(step.as_str()) {
            match &next.task {
                Task::Request { .. } => println!("Enrollment: asking https://{}:{}", next.host, next.port),
                Task::Poll => {
                    println!("Enrollment: waiting for the despot; the code is on the OLED and the relay's page")
                }
                Task::Collect => println!("Enrollment: approved; collecting the credentials"),
                Task::Test(_) => println!("Enrollment: testing the broker with the new credentials"),
                Task::Confirm => println!("Enrollment: confirming"),
            }
            reported = Some(step);
        }
        let outcome = match &next.task {
            Task::Test(mqtt) => Outcome::Broker(broker_test(mqtt)),
            task => {
                let Some((method, path)) = task.route() else {
                    continue;
                };
                let body = match task {
                    Task::Request { body } => Some(body.as_slice()),
                    _ => None,
                };
                https::call(&https::Call {
                    host: &next.host,
                    port: next.port,
                    method,
                    path,
                    pin: next.pin,
                    secret: next.secret.as_deref(),
                    body,
                    digest: None,
                })
            }
        };
        match &outcome {
            Outcome::Answer { cert, status, .. } if next.pin.is_none() => {
                println!(
                    "Enrollment: device certificate {}, answer {status}",
                    crate::backup::hex(cert)
                );
            }
            Outcome::Answer { status, .. } if *status >= 400 => println!("Enrollment: answer {status}"),
            Outcome::Unreachable { reason, .. } => println!("Enrollment: no answer ({reason})"),
            Outcome::Broker(Err(reason)) => println!("Enrollment: broker test failed ({reason})"),
            _ => {}
        }
        if let Some(after) = d.with(|r| r.enrollment_outcome(outcome, seconds())) {
            pause(d, after.min(3600));
        }
    }
}

/// Connect to the broker with the collected credentials and disconnect again: whether they work.
fn broker_test(m: &MqttAccess) -> std::result::Result<(), String> {
    let ca = std::ffi::CString::new(m.ca.as_str()).map_err(|_| "broker CA has a NUL byte".to_string())?;
    // SAFETY: the client below copies this pointer and uses it while connecting; it is dropped before `ca`.
    let ca_bytes: &'static [u8] = unsafe { &*(ca.as_bytes_with_nul() as *const [u8]) };
    let conf = MqttClientConfiguration {
        protocol_version: Some(MqttProtocolVersion::V3_1_1),
        client_id: Some(&m.client_id),
        username: Some(&m.username),
        password: Some(m.password.as_str()),
        server_certificate: Some(X509::pem_until_nul(ca_bytes)),
        reconnect_timeout: None,
        network_timeout: Duration::from_secs(10),
        task_stack: 28672,
        buffer_size: 1024,
        ..Default::default()
    };
    // 0 waiting, 1 connected, 2 failed.
    let result = Arc::new(AtomicU32::new(0));
    let seen = result.clone();
    let client = EspMqttClient::new_cb(&m.uri, &conf, move |event| match event.payload() {
        EventPayload::Connected(_) => seen.store(1, Relaxed),
        EventPayload::Error(_) | EventPayload::Disconnected => {
            let _ = seen.compare_exchange(0, 2, Relaxed, Relaxed);
        }
        _ => {}
    })
    .map_err(|e| format!("{e}"))?;
    let mut outcome = Err("no answer in 20 s".to_string());
    for _ in 0..80 {
        match result.load(Relaxed) {
            1 => {
                outcome = Ok(());
                break;
            }
            2 => {
                outcome = Err("connection refused or failed".into());
                break;
            }
            _ => wait(250),
        }
    }
    drop(client);
    drop(ca);
    outcome
}

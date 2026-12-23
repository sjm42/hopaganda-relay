// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::{
    handle::RawHandle,
    mqtt::client::{EspMqttClient, LwtConfiguration, MqttClientConfiguration, MqttProtocolVersion, QoS},
};
use std::ffi::{CString, c_void};
use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};

/// What a session connects with: the standalone broker settings, or a managed relay's credentials.
struct Plan {
    uri: String,
    root: String,
    client_id: String,
    username: String,
    password: String,
    ca: String,
    managed: bool,
}

impl Plan {
    fn current(r: &Relay<Nvs>, id: &str) -> Option<Plan> {
        if let Some(m) = r.managed_broker() {
            return Some(Plan {
                uri: m.uri.clone(),
                root: m.root.clone(),
                client_id: m.client_id.clone(),
                username: m.username.clone(),
                password: m.password.as_str().into(),
                ca: m.ca.clone(),
                managed: true,
            });
        }
        let b = &r.state.settings.mqtt;
        (!r.managed() && !b.uri.is_empty()).then(|| Plan {
            uri: b.uri.clone(),
            root: b.root.clone(),
            client_id: format!("hopaganda-{id}"),
            username: b.username.clone(),
            password: b.password.clone(),
            ca: b.ca.clone(),
            managed: false,
        })
    }
}

pub(super) fn start(d: Arc<Device>) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("broker".into())
        .stack_size(24576)
        .spawn(move || {
            let mut backoff = 1;
            let mut waiting_for_time = false;
            loop {
                if d.broker_changed.swap(false, Relaxed) {
                    backoff = 1;
                }
                // A central Wi-Fi set on trial that has not reached the broker: back to the last working set.
                if d.with(|r| r.wifi_revert_due(seconds())) {
                    println!(
                        "Wi-Fi: the central profiles did not reach the broker in {} min; restarting on the last \
                         working set",
                        crate::managed::WIFI_TRIAL_S / 60
                    );
                    d.reboot.store(true, Relaxed);
                }
                if !d.status.connected.load(Relaxed) || d.status.pending.load(Relaxed) {
                    wait(400);
                    continue;
                }
                let Some(broker) = d.with(|r| Plan::current(r, &d.id)) else {
                    wait(400);
                    continue;
                };
                // Every certificate looks not yet valid until NTP sets the clock: no TLS attempts before that, and
                // the first one follows at once.
                if broker.uri.starts_with("mqtts://") && utc().is_none() {
                    if !waiting_for_time {
                        println!("MQTT: waiting for the time before connecting over TLS");
                        waiting_for_time = true;
                    }
                    backoff = 1;
                    wait(400);
                    continue;
                }
                waiting_for_time = false;
                let outcome = session(&d, &broker, &mut backoff);
                let was_online = d.status.online.swap(false, Relaxed);
                d.with(|r| r.remotes_session(false));
                let delay = backoff * 750 + unsafe { sys::esp_random() } % (backoff * 250 + 1);
                let reason = outcome.unwrap_or_else(|e| format!("{e:#}"));
                let what = if was_online { "disconnected" } else { "not connected" };
                if d.broker_changed.load(Relaxed) {
                    println!("MQTT: {what} ({reason}); connecting again");
                } else {
                    println!(
                        "MQTT: {what} ({reason}); next attempt in {:.1} s",
                        delay as f32 / 1000.0
                    );
                }
                for _ in (0..delay).step_by(250) {
                    if d.broker_changed.load(Relaxed) {
                        break;
                    }
                    wait(250);
                }
                backoff = (backoff * 2).min(60);
            }
        })
}

#[derive(Default)]
struct Connection {
    connected: AtomicBool,
    failed: AtomicBool,
    /// The broker answered CONNACK with a refusal: bad credentials, or (Politburo down) every login refused.
    refused: AtomicBool,
    subscriptions: AtomicU32,
    /// An optional subscription awaits its SUBACK. Each is sent after every one before is acknowledged, so the next
    /// SUBACK is its own, and a refusal does not end the session.
    optional: AtomicBool,
    /// The broker refused the latest optional subscription.
    optional_refused: AtomicBool,
}

/// A complete received publication, handed from the ESP-MQTT task to the broker thread.
struct Inbound {
    topic: String,
    data: Vec<u8>,
    retained: bool,
}

/// Publications waiting for the broker thread. A full queue drops the newest; retained state returns on reconnect.
/// A bridge also receives the records of its remote relays.
const INBOUND: usize = 32;

struct Receiver {
    device: Arc<Device>,
    state: Arc<Connection>,
    inbound: SyncSender<Inbound>,
    topic: String,
    data: Vec<u8>,
    total: usize,
    retained: bool,
}

/// Record the calling task's unused stack in `low` when it is the lowest seen; 0 means not yet measured. Each counter
/// has a single writing task.
fn stack_low_water(low: &AtomicU32) {
    let free = unsafe { sys::uxTaskGetStackHighWaterMark(std::ptr::null_mut()) };
    let seen = low.load(Relaxed);
    if seen == 0 || free < seen {
        low.store(free, Relaxed);
    }
}

// EspMqttEvent omits RETAIN and the SUBACK return code. Read those fields on
// the client task, where ESP-MQTT serializes callbacks and owns the packet.
// The client task's stack is in PSRAM (CONFIG_MQTT_TASK_STACK_ON_EXTERNAL_MEMORY), so this handler must not touch
// flash: no NVS, OTA or relay lock. It only reassembles publications and queues them for the broker thread.
unsafe extern "C" fn packet(context: *mut c_void, _: sys::esp_event_base_t, id: i32, data: *mut c_void) {
    let rx = unsafe { &mut *context.cast::<Receiver>() };
    stack_low_water(&rx.device.status.mqtt_stack);
    match id {
        sys::esp_mqtt_event_id_t_MQTT_EVENT_CONNECTED => {
            rx.state.connected.store(true, Release);
            return;
        }
        sys::esp_mqtt_event_id_t_MQTT_EVENT_ERROR | sys::esp_mqtt_event_id_t_MQTT_EVENT_DISCONNECTED => {
            let error = unsafe { data.cast::<sys::esp_mqtt_event_t>().as_ref() }
                .and_then(|event| unsafe { event.error_handle.as_ref() });
            if error.is_some_and(|e| e.error_type == sys::esp_mqtt_error_type_t_MQTT_ERROR_TYPE_CONNECTION_REFUSED) {
                rx.state.refused.store(true, Release);
            }
            rx.state.failed.store(true, Release);
            return;
        }
        _ => {}
    }
    let Some(event) = (unsafe { data.cast::<sys::esp_mqtt_event_t>().as_ref() }) else {
        return;
    };
    if id == sys::esp_mqtt_event_id_t_MQTT_EVENT_SUBSCRIBED {
        let refused = event.data_len > 0 && !event.data.is_null() && unsafe { *event.data.cast::<u8>() } == 0x80;
        if rx.state.optional.swap(false, AcqRel) {
            rx.state.optional_refused.store(refused, Release);
            rx.state.subscriptions.fetch_add(1, Release);
        } else if refused {
            rx.state.failed.store(true, Release);
        } else {
            rx.state.subscriptions.fetch_add(1, Release);
        }
        return;
    }
    if event.current_data_offset == 0 {
        rx.total = 0;
        rx.data.clear();
        if !(1..160).contains(&event.topic_len) || event.topic.is_null() || !(1..=16384).contains(&event.total_data_len)
        {
            return;
        }
        let bytes = unsafe { std::slice::from_raw_parts(event.topic.cast::<u8>(), event.topic_len as usize) };
        let Ok(topic) = str::from_utf8(bytes) else { return };
        rx.topic = topic.into();
        rx.retained = event.retain;
        rx.total = event.total_data_len as usize;
    }
    if rx.total == 0
        || rx.data.len() != event.current_data_offset as usize
        || event.data_len <= 0
        || event.data.is_null()
        || event.data_len as usize > rx.total - rx.data.len()
    {
        rx.total = 0;
        return;
    }
    rx.data
        .extend_from_slice(unsafe { std::slice::from_raw_parts(event.data.cast::<u8>(), event.data_len as usize) });
    if rx.data.len() == rx.total {
        rx.total = 0;
        let message = Inbound {
            topic: std::mem::take(&mut rx.topic),
            data: std::mem::take(&mut rx.data),
            retained: rx.retained,
        };
        if rx.inbound.try_send(message).is_err() {
            println!("MQTT: input queue full, publication dropped");
        }
    }
}

/// The SSID of the network the station is joined to.
fn joined_ssid() -> Option<String> {
    let mut info = sys::wifi_ap_record_t::default();
    if unsafe { sys::esp_wifi_sta_get_ap_info(&mut info) } != sys::ESP_OK {
        return None;
    }
    let end = info.ssid.iter().position(|&b| b == 0).unwrap_or(info.ssid.len());
    String::from_utf8(info.ssid[..end].to_vec()).ok()
}

/// One client session, from connecting until it ends. Returns why it ended.
fn session(d: &Arc<Device>, b: &Plan, backoff: &mut u32) -> anyhow::Result<String> {
    let prefix = format!("{}/relay/{}", b.root, d.id);
    let id = &b.client_id;
    let availability = format!("{prefix}/availability");
    let tls = b.uri.starts_with("mqtts://");
    // Only the broker uses the global trust store. Replace its dynamically
    // configured CA after the previous client has been dropped.
    let custom = tls && !b.ca.is_empty();
    unsafe {
        sys::esp_tls_free_global_ca_store();
    }
    if custom {
        let ca = CString::new(b.ca.as_str())?;
        sys::esp!(unsafe { sys::esp_tls_set_global_ca_store(ca.as_ptr().cast(), ca.as_bytes_with_nul().len() as _) })?;
    }
    let conf = MqttClientConfiguration {
        protocol_version: Some(MqttProtocolVersion::V3_1_1),
        client_id: Some(id),
        // Managed: the broker publishes the Will at most about 90 s after a silent failure.
        keep_alive_interval: b.managed.then_some(Duration::from_secs(60)),
        username: (!b.username.is_empty()).then_some(&b.username),
        password: (!b.password.is_empty()).then_some(&b.password),
        lwt: Some(LwtConfiguration {
            topic: &availability,
            payload: b"offline",
            qos: QoS::AtLeastOnce,
            retain: true,
        }),
        reconnect_timeout: None,
        network_timeout: Duration::from_secs(8),
        task_stack: 28672,
        outbox_limit: Some(16384),
        buffer_size: 2048,
        use_global_ca_store: custom,
        crt_bundle_attach: if tls && !custom {
            Some(sys::esp_crt_bundle_attach)
        } else {
            None
        },
        ..Default::default()
    };
    let state = Arc::new(Connection::default());
    let (inbound, queue) = sync_channel::<Inbound>(INBOUND);
    // Declare the context first so the client stops and joins its task before it drops.
    let mut rx = Box::new(Receiver {
        state: state.clone(),
        device: d.clone(),
        inbound,
        topic: String::new(),
        data: Vec::new(),
        total: 0,
        retained: false,
    });
    // The high-level event decoder assumes UTF-8. Decode incoming packets in
    // the registered handler so invalid text can be rejected without a panic.
    let mut client = EspMqttClient::new_cb(&b.uri, &conf, |_| {})?;
    let context = std::ptr::from_mut(rx.as_mut()).cast();
    for event in [
        sys::esp_mqtt_event_id_t_MQTT_EVENT_CONNECTED,
        sys::esp_mqtt_event_id_t_MQTT_EVENT_DISCONNECTED,
        sys::esp_mqtt_event_id_t_MQTT_EVENT_ERROR,
        sys::esp_mqtt_event_id_t_MQTT_EVENT_DATA,
        sys::esp_mqtt_event_id_t_MQTT_EVENT_SUBSCRIBED,
    ] {
        sys::esp!(unsafe { sys::esp_mqtt_client_register_event(client.handle(), event, Some(packet), context) })?;
    }
    let begin = seconds();
    // Commands are optional: a broker whose Politburo predates them refuses the subscription, and the relay then
    // works on without pairing from Politburo.
    let (suffixes, optional): (&[&str], Option<&str>) = if b.managed {
        let [required @ .., command] = &crate::managed::MANAGED_SUFFIXES;
        (required, Some(command))
    } else {
        (&["set", "set/json", "set/text"], None)
    };
    let wanted = suffixes.len() + usize::from(optional.is_some());
    let mut optional_sent = false;
    let mut subscribed = false;
    let mut force = true;
    let mut restarting = false;
    let (mut heartbeat, mut telemetry) = (0, 0);
    while !state.failed.load(Acquire) && d.status.connected.load(Relaxed) && !d.broker_changed.load(Relaxed) {
        while let Ok(message) = queue.try_recv() {
            if d.broker_changed.load(Relaxed) || d.status.pending.load(Relaxed) {
                continue;
            }
            d.with(|r| {
                let accepted = if b.managed {
                    r.managed_input(&b.root, &message.topic, &message.data, seconds(), utc())
                        .is_ok()
                } else {
                    r.mqtt(&message.topic, &message.data, message.retained, seconds(), utc())
                        .is_ok()
                };
                if !accepted {
                    r.event(seconds(), "MQTT input rejected");
                }
            });
        }
        stack_low_water(&d.status.broker_stack);
        if b.managed && !restarting && d.with(|r| std::mem::take(&mut r.intake.restart_wanted)) {
            // Report the accepted settings before restarting into them.
            restarting = true;
            force = true;
        }
        let now = seconds();
        if state.connected.load(Acquire) && !subscribed {
            for suffix in suffixes {
                client.subscribe(&format!("{prefix}/{suffix}"), QoS::AtLeastOnce)?;
            }
            subscribed = true;
        }
        if let Some(suffix) = optional
            && !optional_sent
            && state.subscriptions.load(Acquire) as usize >= suffixes.len()
        {
            state.optional.store(true, Release);
            client.subscribe(&format!("{prefix}/{suffix}"), QoS::AtLeastOnce)?;
            optional_sent = true;
        }
        if state.subscriptions.load(Acquire) as usize >= wanted {
            if !d.status.online.load(Relaxed) {
                let granted = optional.is_some() && !state.optional_refused.load(Acquire);
                if optional.is_some() && !granted {
                    println!("MQTT: the broker refused relay commands; pairing from Politburo needs Politburo 1.4.0");
                }
                d.with(|r| r.remote_pairing = granted);
            }
            if !d.status.online.load(Relaxed) {
                client.enqueue(&availability, QoS::AtLeastOnce, true, b"online")?;
                d.status.online.store(true, Relaxed);
                *backoff = 1;
                let managed = if b.managed { " (managed)" } else { "" };
                println!("MQTT: connected to {} as {id}{managed}", b.uri);
                if b.managed {
                    d.with(|r| {
                        r.wifi_works(seconds());
                        r.resubmit_pairings();
                        r.remotes_session(true);
                    });
                }
            }
            if b.managed {
                // Politburo's ACL allows the managed records only: no standalone status or telemetry. On connect the
                // relay republishes every retained record it owns: the broker keeps them in RAM only.
                if let Some(report) = d.with(|r| {
                    if !force && !r.report_pending {
                        return None;
                    }
                    r.report_pending = false;
                    // Fresh acceptance changes the content revision in the status record too.
                    Some(r.managed_acceptance())
                }) {
                    if let Some(report) = report {
                        client.enqueue(&format!("{prefix}/reported"), QoS::AtLeastOnce, true, &report)?;
                    }
                    heartbeat = now;
                }
                if let Some(report) = d.with(|r| {
                    if !force && !r.intake.report_pending {
                        return None;
                    }
                    r.intake.report_pending = false;
                    r.config_reported(utc_ms(), joined_ssid()).ok()
                }) {
                    client.enqueue(&format!("{prefix}/config/reported"), QoS::AtLeastOnce, true, &report)?;
                }
                for (display, status) in d.with(|r| r.take_display_statuses(force)) {
                    client.enqueue(
                        &format!("{prefix}/display/{display}/status"),
                        QoS::AtLeastOnce,
                        true,
                        &status,
                    )?;
                }
                // Pairing progress for Politburo: live, never retained.
                for report in d.with(|r| r.take_command_reports(utc_ms())) {
                    client.enqueue(&format!("{prefix}/command/reported"), QoS::AtLeastOnce, false, &report)?;
                }
                // Topics of remote relays, one at a time: the broker may refuse one that Politburo has just removed.
                if !state.optional.load(Acquire)
                    && let Some(topic) = d.with(|r| r.remote_subscription())
                {
                    state.optional.store(true, Release);
                    client.subscribe(&format!("{}/{topic}", b.root), QoS::AtLeastOnce)?;
                }
                for p in d.with(|r| r.remote_publications(now)) {
                    client.enqueue(
                        &format!("{}/{}", b.root, p.topic),
                        QoS::AtLeastOnce,
                        p.retain,
                        &p.payload,
                    )?;
                }
                force = false;
                if restarting {
                    println!("MQTT: restarting for central settings or a new relay image; going offline");
                    client.enqueue(&availability, QoS::AtLeastOnce, true, b"offline")?;
                    wait(1500);
                    d.reboot.store(true, Relaxed);
                    return Ok("restarting for central settings".into());
                }
                if now >= heartbeat {
                    let memory = unsafe {
                        [
                            sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL) as u32,
                            sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_INTERNAL) as u32,
                            sys::heap_caps_get_free_size(sys::MALLOC_CAP_SPIRAM) as u32,
                        ]
                    };
                    let rssi = i8::try_from(d.status.rssi.load(Relaxed)).ok().filter(|r| *r != 0);
                    let address = d.status.address.lock().ok().and_then(|a| *a).and_then(|ip| match ip {
                        std::net::IpAddr::V4(v4) => Some(v4),
                        std::net::IpAddr::V6(_) => None,
                    });
                    let status = d.with(|r| r.managed_status(now, utc_ms(), rssi, address, memory));
                    if let Ok(status) = status {
                        client.enqueue(&format!("{prefix}/status"), QoS::AtLeastOnce, true, &status)?;
                    }
                    heartbeat = now + d.with(|r| r.managed_heartbeat_s());
                }
                wait(300);
                continue;
            }
            if let Some(report) = d.with(|r| {
                if !force && !r.report_pending {
                    return None;
                }
                let report = r.acceptance().ok()?;
                r.report_pending = false;
                Some(report)
            }) {
                force = client
                    .enqueue(&format!("{prefix}/reported"), QoS::AtLeastOnce, true, &report)
                    .is_err();
            }
            if now >= heartbeat {
                let body = json!({"relay":d.id,"uptime_s":now,"rssi_dbm":d.status.rssi.load(Relaxed),"displays":0,"limit":4096});
                client.enqueue(
                    &format!("{prefix}/status"),
                    QoS::AtLeastOnce,
                    true,
                    body.to_string().as_bytes(),
                )?;
                heartbeat = now + 60;
            }
            if now >= telemetry {
                client.enqueue(
                    &format!("{prefix}/telemetry"),
                    QoS::AtMostOnce,
                    false,
                    d.metrics().to_string().as_bytes(),
                )?;
                telemetry = now + 300;
            }
        } else if now - begin > 25 {
            break;
        }
        wait(300);
    }
    if d.status.online.load(Relaxed) {
        let _ = client.publish(&availability, QoS::AtLeastOnce, true, b"offline");
    }
    Ok(if d.broker_changed.load(Relaxed) {
        "broker settings changed"
    } else if !d.status.connected.load(Relaxed) {
        "Wi-Fi down"
    } else if state.refused.load(Acquire) {
        "the broker refused the credentials"
    } else if state.failed.load(Acquire) {
        if d.status.online.load(Relaxed) {
            "connection lost"
        } else {
            "connection failed"
        }
    } else {
        "no session within 25 s"
    }
    .into())
}

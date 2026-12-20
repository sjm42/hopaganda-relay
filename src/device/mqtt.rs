// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::{
    handle::RawHandle,
    mqtt::client::{EspMqttClient, LwtConfiguration, MqttClientConfiguration, MqttProtocolVersion, QoS},
};
use settings::Broker;
use std::ffi::{CString, c_void};
use std::sync::atomic::Ordering::{Acquire, Release};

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
                if !d.status.connected.load(Relaxed)
                    || d.status.pending.load(Relaxed)
                    || d.with(|r| r.state.settings.mqtt.uri.is_empty())
                {
                    wait(400);
                    continue;
                }
                let broker = d.with(|r| r.state.settings.mqtt.clone());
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
    subscriptions: AtomicU32,
}

/// A complete received publication, handed from the ESP-MQTT task to the broker thread.
struct Inbound {
    topic: String,
    data: Vec<u8>,
    retained: bool,
}

/// Publications waiting for the broker thread. A full queue drops the newest; retained state returns on reconnect.
const INBOUND: usize = 16;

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
            rx.state.failed.store(true, Release);
            return;
        }
        _ => {}
    }
    let Some(event) = (unsafe { data.cast::<sys::esp_mqtt_event_t>().as_ref() }) else {
        return;
    };
    if id == sys::esp_mqtt_event_id_t_MQTT_EVENT_SUBSCRIBED {
        if event.data_len > 0 && !event.data.is_null() && unsafe { *event.data.cast::<u8>() } == 0x80 {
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

/// One client session, from connecting until it ends. Returns why it ended.
fn session(d: &Arc<Device>, b: &Broker, backoff: &mut u32) -> anyhow::Result<String> {
    let prefix = format!("{}/relay/{}", b.root, d.id);
    let id = format!("hopaganda-{}", d.id);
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
        client_id: Some(&id),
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
    let mut subscribed = false;
    let mut force = true;
    let (mut heartbeat, mut telemetry) = (0, 0);
    while !state.failed.load(Acquire) && d.status.connected.load(Relaxed) && !d.broker_changed.load(Relaxed) {
        while let Ok(message) = queue.try_recv() {
            if d.broker_changed.load(Relaxed) || d.status.pending.load(Relaxed) {
                continue;
            }
            d.with(|r| {
                if r.mqtt(&message.topic, &message.data, message.retained, seconds(), utc())
                    .is_err()
                {
                    r.event(seconds(), "MQTT input rejected");
                }
            });
        }
        stack_low_water(&d.status.broker_stack);
        let now = seconds();
        if state.connected.load(Acquire) && !subscribed {
            for suffix in ["set", "set/json", "set/text"] {
                client.subscribe(&format!("{prefix}/{suffix}"), QoS::AtLeastOnce)?;
            }
            subscribed = true;
        }
        if state.subscriptions.load(Acquire) >= 3 {
            if !d.status.online.load(Relaxed) {
                client.enqueue(&availability, QoS::AtLeastOnce, true, b"online")?;
                d.status.online.store(true, Relaxed);
                *backoff = 1;
                println!("MQTT: connected to {} as {id}", b.uri);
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

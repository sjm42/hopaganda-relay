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
                let _ = session(&d, &broker, &mut backoff);
                d.status.online.store(false, Relaxed);
                let delay = backoff * 750 + unsafe { sys::esp_random() } % (backoff * 250 + 1);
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

struct Receiver {
    device: Arc<Device>,
    state: Arc<Connection>,
    topic: String,
    data: Vec<u8>,
    total: usize,
    retained: bool,
}

// EspMqttEvent omits RETAIN and the SUBACK return code. Read those fields on
// the client task, where ESP-MQTT serializes callbacks and owns the packet.
unsafe extern "C" fn packet(context: *mut c_void, _: sys::esp_event_base_t, id: i32, data: *mut c_void) {
    let rx = unsafe { &mut *context.cast::<Receiver>() };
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
        if !rx.device.broker_changed.load(Relaxed) && !rx.device.status.pending.load(Relaxed) {
            rx.device.with(|r| {
                if r.mqtt(&rx.topic, &rx.data, rx.retained, seconds(), utc()).is_err() {
                    r.event(seconds(), "MQTT input rejected");
                }
            });
        }
    }
}

fn session(d: &Arc<Device>, b: &Broker, backoff: &mut u32) -> anyhow::Result<()> {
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
    // Declare the context first so the client stops and joins its task before it drops.
    let mut rx = Box::new(Receiver {
        state: state.clone(),
        device: d.clone(),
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
    Ok(())
}

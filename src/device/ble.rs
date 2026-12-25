// SPDX-License-Identifier: MIT
//! BLE peripheral for displays. NimBLE runs the callbacks on its host task; each takes the relay lock only for a
//! decision or a record write, never over a radio wait. A one-second loop applies queued bond deletions and keeps
//! the advertisement in step with the enrollment window.
use super::*;
use esp32_nimble::{
    BLEAddress, BLEAddressType, BLEAdvertisementData, BLEConnDesc, BLEDevice, NimbleProperties,
    enums::{AuthReq, SecurityIOCap},
    utilities::BleUuid,
};
use hopaganda_proto::link;
use std::collections::BTreeMap;

const STACK: usize = 8 * 1024;
const MAX_LINKS: usize = 4;
const SWEEP_S: u64 = 30;

fn uuid(text: &str) -> anyhow::Result<BleUuid> {
    BleUuid::from_uuid128_string(text).map_err(|e| anyhow::anyhow!("UUID {text}: {e:?}"))
}

fn address(a: BLEAddress) -> Address {
    Address {
        bytes: a.as_be_bytes(),
        random: matches!(a.addr_type(), BLEAddressType::Random | BLEAddressType::RandomID),
    }
}

fn ble_address(a: Address) -> BLEAddress {
    BLEAddress::from_be_bytes(
        a.bytes,
        if a.random {
            BLEAddressType::Random
        } else {
            BLEAddressType::Public
        },
    )
}

#[derive(Default)]
struct Links {
    /// Latest response per connection handle, served by the next read.
    responses: BTreeMap<u16, Vec<u8>>,
    /// Bonds to delete when their connection closes.
    forget: BTreeMap<u16, Address>,
    /// Bonds to delete from the loop.
    queued: Vec<Address>,
    /// A passkey was requested since the last encryption change, so that change was a new pairing.
    pairing: bool,
    /// What each open connection has done, printed as one line when it closes.
    visits: BTreeMap<u16, Visit>,
}

/// A display's power state in console words.
fn power_text(power: link::Power) -> &'static str {
    match power {
        link::Power::Battery => "on battery",
        link::Power::Charging => "charging",
        link::Power::Charged => "charged",
        link::Power::External => "external power, not charging",
    }
}

/// One display's visit, summarised on the console when the link closes.
struct Visit {
    began: u64,
    peer: Address,
    rssi: Option<i8>,
    /// The relay as the display hears it, from its greeting.
    heard: Option<i8>,
    /// Battery voltage the display reported in its greeting.
    battery_mv: Option<u16>,
    /// Power source and charging state the display reported in its greeting.
    power: Option<link::Power>,
    display: Option<String>,
    /// The display's name and ID, or its ID while it has no name.
    label: Option<String>,
    start: Option<&'static str>,
    events: Vec<String>,
    /// Revision, bytes, chunks and start of a transfer in progress.
    fetch: Option<(u64, usize, u32, u64)>,
    firmware: Option<Firmware>,
}

/// A display firmware transfer within one visit.
struct Firmware {
    version: String,
    total: u32,
    /// Furthest byte sent.
    sent: u32,
    /// Where this visit's part began: past zero when the display resumes a transfer its last link dropped.
    from: u32,
    chunks: u32,
    began: u64,
    /// Last progress line, in tenths of the package.
    reported: u32,
}

impl Firmware {
    fn rate(&self) -> f32 {
        self.sent.saturating_sub(self.from) as f32 / (millis() - self.began).max(1) as f32
    }
}

impl Visit {
    fn new(peer: Address) -> Self {
        Self {
            began: millis(),
            peer,
            rssi: None,
            heard: None,
            battery_mv: None,
            power: None,
            display: None,
            label: None,
            start: None,
            events: Vec::new(),
            fetch: None,
            firmware: None,
        }
    }

    /// Record what one exchange meant. Both sides were already validated; anything undecodable is skipped. `held`
    /// names the relay's firmware package, for a transfer resumed without an offer in this visit.
    fn note(
        &mut self,
        request: &[u8],
        response: &[u8],
        name: Option<String>,
        held: impl FnOnce() -> Option<(String, u32)>,
    ) {
        let (Ok(request), Ok(response)) = (link::decode_request(request), link::decode_response(response)) else {
            return;
        };
        use link::{Request as Q, Response as A};
        match (request, response) {
            (Q::Hello(hello), answer) => {
                let build = hello
                    .build
                    .map(|b| format!(" build {}", crate::displays::short_build(&b)))
                    .unwrap_or_default();
                let label = match name {
                    Some(name) => format!("{name} ({})", hello.display),
                    None => hello.display.to_string(),
                };
                self.display = Some(format!("{label} {} {}{build}", hello.model, hello.firmware));
                self.label = Some(label);
                self.heard = hello.relay_rssi_dbm;
                self.battery_mv = hello.battery_mv;
                self.power = hello.power;
                self.start = Some(match hello.start {
                    link::Start::PowerUp => "power-up",
                    link::Start::Reset => "reset",
                    link::Start::Abnormal => "after a crash",
                    link::Start::Timer => "timer",
                    link::Start::Button => "button",
                    link::Start::Maintenance => "maintenance",
                });
                self.events.push(match answer {
                    A::Welcome { status, .. } => match status {
                        link::Status::Known => "checked in".into(),
                        link::Status::Enrolled => "enrolled".into(),
                        link::Status::Removed => "told it is removed".into(),
                    },
                    A::Rejected(reason) => format!("refused ({reason:?})"),
                    _ => "odd greeting answer".into(),
                });
                if let Some(address) = hello.address {
                    self.events
                        .push(format!("page at http://{}/", std::net::Ipv4Addr::from(address)));
                }
            }
            (Q::Sync, A::Current) => self.events.push("content current".into()),
            (Q::Sync, A::Offer(offer)) => self
                .events
                .push(format!("offered revision {} ({} bytes)", offer.revision, offer.bytes)),
            (Q::Fetch { revision, .. }, A::Chunk { data, .. }) => {
                let (_, bytes, chunks, _) = self.fetch.get_or_insert((revision, 0, 0, millis()));
                *bytes += data.len();
                *chunks += 1;
            }
            (Q::Firmware, A::Firmware(offer)) => {
                let build = offer
                    .build
                    .map(|b| format!(" build {}", crate::displays::short_build(&b)))
                    .unwrap_or_default();
                let forced = if offer.force { " (forced)" } else { "" };
                self.events
                    .push(format!("offered firmware {}{build}{forced}", offer.version));
                self.firmware = Some(Firmware {
                    version: offer.version.into(),
                    total: offer.bytes,
                    sent: 0,
                    from: 0,
                    chunks: 0,
                    began: millis(),
                    reported: 0,
                });
            }
            (Q::FirmwareFetch { offset, .. }, A::Chunk { data, .. }) => {
                if self.firmware.is_none()
                    && let Some((version, total)) = held()
                {
                    self.events.push(format!(
                        "resumed firmware {version} at {offset} of {total} bytes ({}%)",
                        u64::from(offset) * 100 / u64::from(total.max(1))
                    ));
                    self.firmware = Some(Firmware {
                        version,
                        total,
                        sent: offset,
                        from: offset,
                        chunks: 0,
                        began: millis(),
                        reported: (u64::from(offset) * 10 / u64::from(total.max(1))) as u32,
                    });
                }
                let Some(firmware) = self.firmware.as_mut() else {
                    return;
                };
                if firmware.chunks == 0 {
                    firmware.began = millis();
                }
                firmware.chunks += 1;
                firmware.sent = firmware.sent.max(offset + data.len() as u32);
                let tenths = (u64::from(firmware.sent) * 10 / u64::from(firmware.total.max(1))) as u32;
                if tenths > firmware.reported {
                    firmware.reported = tenths;
                    let who = self.label.as_deref().unwrap_or("display");
                    println!(
                        "BLE: firmware {} to {who}: {}%, {} of {} kB, {:.1} kB/s",
                        firmware.version,
                        tenths * 10,
                        firmware.sent / 1000,
                        firmware.total / 1000,
                        firmware.rate()
                    );
                }
            }
            (Q::FirmwareFetch { .. }, A::Rejected(link::Reject::Stale)) => {
                self.events
                    .push("firmware transfer stale: package replaced or refetched".into());
            }
            (Q::Fetch { .. }, A::Rejected(link::Reject::Stale)) => {
                self.fetch = None;
                self.events.push("transfer stale: content changed".into());
            }
            (Q::Settings, A::Settings(record)) => self.events.push(format!("sent settings ({} bytes)", record.len())),
            (Q::Stored(state), A::Ack) => match self.fetch.take() {
                Some((revision, bytes, chunks, began)) if revision == state.revision => self.events.push(format!(
                    "sent revision {revision}: {bytes} bytes in {chunks} chunks, {:.1} s",
                    (millis() - began) as f32 / 1000.0
                )),
                _ => self.events.push(format!("holds revision {} already", state.revision)),
            },
            (Q::PowerTimes(times), A::Ack) => {
                if let Some(since) = times.battery_since {
                    self.events.push(format!(
                        "on battery since {}",
                        crate::console::wall(since.saturating_mul(1000))
                    ));
                }
            }
            (_, A::Rejected(reason)) => self.events.push(format!("refused ({reason:?})")),
            _ => {}
        }
    }

    fn summary(mut self, reason: std::result::Result<(), esp32_nimble::BLEError>) -> String {
        if let Some((revision, bytes, ..)) = self.fetch.take() {
            self.events
                .push(format!("transfer of revision {revision} cut at {bytes} bytes"));
        }
        if let Some(f) = self.firmware.take().filter(|f| f.chunks > 0) {
            self.events.push(if f.sent >= f.total {
                format!(
                    "sent firmware {}: {} bytes in {} chunks, {:.1} s, {:.1} kB/s",
                    f.version,
                    f.sent - f.from.min(f.sent),
                    f.chunks,
                    (millis() - f.began) as f32 / 1000.0,
                    f.rate()
                )
            } else {
                format!(
                    "firmware {} transfer cut at {} of {} bytes ({}%), {:.1} kB/s",
                    f.version,
                    f.sent,
                    f.total,
                    u64::from(f.sent) * 100 / u64::from(f.total.max(1)),
                    f.rate()
                )
            });
        }
        let who = self.display.unwrap_or_else(|| format!("peer {}", self.peer));
        let start = self.start.map(|s| format!(" ({s})")).unwrap_or_default();
        // The weaker direction limits the link.
        let signal = match (self.rssi, self.heard) {
            (Some(here), Some(there)) => format!(", {here}/{there} dBm {}", signal(here.min(there))),
            (Some(dbm), None) | (None, Some(dbm)) => format!(", {dbm} dBm {}", signal(dbm)),
            (None, None) => String::new(),
        };
        let power = self.power.map(|p| format!(" {}", power_text(p))).unwrap_or_default();
        let battery = match self.battery_mv {
            Some(mv) => format!(", battery {:.2} V{power}", f32::from(mv) / 1000.0),
            None if self.power.is_some() => format!(",{power}"),
            None => String::new(),
        };
        let events = if self.events.is_empty() {
            "connected only".into()
        } else {
            self.events.join(", ")
        };
        let closed = match reason {
            Ok(()) => "closed".into(),
            Err(e) => match e.code() {
                0x213 => "closed by display".into(),
                0x216 => "closed by relay".into(),
                0x208 => "link lost".into(),
                _ => format!("closed: {e}"),
            },
        };
        format!(
            "Display {who}{start}{signal}{battery}: {events}. {:.1} s, {closed}",
            (millis() - self.began) as f32 / 1000.0
        )
    }
}

/// A plain-words reading of received signal strength.
fn signal(dbm: i8) -> &'static str {
    match dbm {
        -60.. => "strong",
        -70..=-61 => "good",
        -80..=-71 => "fair",
        _ => "weak",
    }
}

fn links() -> &'static Mutex<Links> {
    static LINKS: OnceLock<Mutex<Links>> = OnceLock::new();
    LINKS.get_or_init(Mutex::default)
}

fn with_links<T>(f: impl FnOnce(&mut Links) -> T) -> T {
    f(&mut links().lock().unwrap_or_else(|e| e.into_inner()))
}

fn random_passkey() -> u32 {
    unsafe { sys::esp_random() % 1_000_000 }
}

fn secure(desc: &BLEConnDesc) -> bool {
    desc.encrypted() && desc.authenticated() && desc.bonded()
}

pub(super) fn start(device: Arc<Device>) -> anyhow::Result<thread::JoinHandle<()>> {
    // NimBLE logs every advertising restart, and esp32-nimble warns about link events it does not use. Each visit gets
    // one summary line instead.
    unsafe {
        sys::esp_log_level_set(c"NimBLE".as_ptr(), sys::esp_log_level_t_ESP_LOG_WARN);
        sys::esp_log_level_set(
            c"esp32_nimble::server::ble_server".as_ptr(),
            sys::esp_log_level_t_ESP_LOG_ERROR,
        );
    }
    let ble = BLEDevice::take();
    ble.security()
        .set_auth(AuthReq::all())
        .set_io_cap(SecurityIOCap::KeyboardOnly)
        .resolve_rpa();
    let server = ble.get_server();
    server.advertise_on_disconnect(true);

    let d = device.clone();
    server.on_connect(move |server, desc| {
        let peer = address(desc.id_address());
        if !d.with(|r| r.ble_peer_allowed(peer, seconds())) {
            // Unknown peers get no pairing attempt outside an enrollment window.
            warnln!("BLE: refused {peer}: not a known display and no enrollment window");
            let _ = server.disconnect(desc.conn_handle());
            return;
        }
        with_links(|l| l.visits.insert(desc.conn_handle(), Visit::new(peer)));
    });
    let d = device.clone();
    server.on_passkey_request(move || {
        with_links(|l| l.pairing = true);
        // Outside a window a random key makes the pairing fail.
        d.with(|r| r.enrolling(seconds())).unwrap_or_else(random_passkey)
    });
    let d = device.clone();
    server.on_authentication_complete(move |server, desc, result| {
        let fresh = with_links(|l| std::mem::take(&mut l.pairing));
        let peer = address(desc.id_address());
        let ok = result.is_ok() && secure(desc);
        if fresh {
            with_links(|l| {
                l.responses.remove(&desc.conn_handle());
                if let Some(visit) = l.visits.get_mut(&desc.conn_handle()) {
                    visit.events.push(if ok { "paired" } else { "pairing failed" }.into());
                }
            });
        }
        if fresh {
            d.with(|r| r.ble_paired(peer, ok, seconds()));
        }
        if !ok {
            let _ = server.disconnect(desc.conn_handle());
        }
    });
    let d = device.clone();
    server.on_disconnect(move |desc, reason| {
        let visit = with_links(|l| l.visits.remove(&desc.conn_handle()));
        if let Some(visit) = visit {
            println!("{}", visit.summary(reason));
        }
        with_links(|l| {
            l.responses.remove(&desc.conn_handle());
            if let Some(peer) = l.forget.remove(&desc.conn_handle()) {
                l.queued.push(peer);
            }
        });
        d.status
            .ble_links
            .store(BLEDevice::take().get_server().connected_count() as u32, Relaxed);
    });

    let service = server.create_service(uuid(link::SERVICE_UUID)?);
    let exchange = service.lock().create_characteristic(
        uuid(link::EXCHANGE_UUID)?,
        NimbleProperties::READ
            | NimbleProperties::READ_ENC
            | NimbleProperties::READ_AUTHEN
            | NimbleProperties::WRITE
            | NimbleProperties::WRITE_ENC
            | NimbleProperties::WRITE_AUTHEN,
    );
    let d = device.clone();
    exchange.lock().on_write(move |args| {
        let desc = args.desc();
        let handle = desc.conn_handle();
        let peer = address(desc.id_address());
        let rssi = desc.get_rssi().ok();
        let request = args.recv_data().to_vec();
        let (response, outcome, held, name) = d.with(|r| {
            let (response, outcome) = r.ble_exchange(peer, secure(desc), rssi, &request, seconds(), utc_ms());
            (response, outcome, r.display_firmware_held(), r.display_name(peer))
        });
        with_links(|l| {
            if let Some(visit) = l.visits.get_mut(&handle) {
                visit.rssi = rssi.or(visit.rssi);
                visit.note(&request, &response, name, || held);
                if outcome == LinkOutcome::FirmwareWaits {
                    visit.events.push("firmware waits for another display".into());
                }
            }
            l.responses.insert(handle, response);
            if let LinkOutcome::ForgetOnDisconnect(peer) = outcome {
                l.forget.insert(handle, peer);
            }
        });
    });
    exchange.lock().on_read(|characteristic, desc| {
        // A read without a preceding request gets Rejected(Malformed), as the link contract says.
        let response = with_links(|l| l.responses.get(&desc.conn_handle()).cloned()).unwrap_or_else(|| {
            link::encode_response(&link::Response::Rejected(link::Reject::Malformed)).unwrap_or_default()
        });
        characteristic.set_value(&response);
    });

    let name = format!("hg-relay-{}", &device.id[6..]);
    let service_uuid = uuid(link::SERVICE_UUID)?;
    let advertise = move |enrolling: bool| -> anyhow::Result<()> {
        let mut advertising = BLEDevice::take().get_advertising().lock();
        advertising.reset()?;
        let mut data = BLEAdvertisementData::new();
        data.name(&name);
        data.service_data(service_uuid, &link::advertisement(enrolling));
        advertising.scan_response(true).set_data(&mut data)?;
        Ok(advertising.start()?)
    };
    if device.with(|r| r.bind_legacy_display_bonds()).is_err() {
        warnln!("BLE: could not bind existing display associations to their stored bonds");
    }
    advertise(false)?;
    device.status.ble.store(true, Relaxed);

    thread::Builder::new()
        .name("ble".into())
        .stack_size(STACK)
        .spawn(move || {
            let mut enrolling = false;
            let mut sweep = 0;
            let mut attempted = None;
            loop {
                wait(1000);
                let now = seconds();
                // Render changed content without holding the relay lock. A failed rendering waits for new content.
                let wanted = device.with(|r| {
                    let (input, revision) = r.render_input();
                    r.rendering_due().map(|panel| (input, revision, panel))
                });
                if let Some(wanted) = wanted.filter(|w| attempted.as_ref() != Some(w)) {
                    let began = millis();
                    let rendering = render_in_psram(wanted.0.clone(), wanted.1, wanted.2, "BLE");
                    match &rendering {
                        Ok(r) => println!(
                            "BLE: rendered revision {} in {} ms, {} bytes",
                            wanted.1,
                            millis() - began,
                            r.bytes()
                        ),
                        Err(e) => eprintln!("BLE: cannot render revision {}: {e}", wanted.1),
                    }
                    device.with(|r| r.set_rendering(wanted.0.clone(), rendering, seconds()));
                    attempted = Some(wanted);
                }
                let (window, mut forget) = device.with(|r| (r.enrolling(now).is_some(), r.take_forgotten()));
                forget.extend(with_links(|l| std::mem::take(&mut l.queued)));
                let ble = BLEDevice::take();
                for peer in forget {
                    // Unpairing also ends any connection with the peer.
                    if ble.delete_bond(&ble_address(peer)).is_err() {
                        eprintln!("BLE: cannot delete bond {peer}");
                    }
                }
                if now >= sweep {
                    sweep = now + SWEEP_S;
                    // Drop bonds from pairings that never completed an introduction.
                    let links = ble.get_server().connected_count();
                    if links == 0
                        && let Ok(bonded) = ble.bonded_addresses()
                    {
                        for peer in bonded
                            .into_iter()
                            .filter(|a| !device.with(|r| r.bond_wanted(address(*a))))
                        {
                            let _ = ble.delete_bond(&peer);
                        }
                    }
                }
                let links = ble.get_server().connected_count();
                device.status.ble_links.store(links as u32, Relaxed);
                let stopped = !ble.get_advertising().lock().is_advertising() && links < MAX_LINKS;
                if (window != enrolling || stopped) && advertise(window).is_ok() {
                    enrolling = window;
                }
            }
        })
        .map_err(Into::into)
}

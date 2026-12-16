// SPDX-License-Identifier: MIT
//! ESP32-S3 services. Each task owns its driver, with short, serialized access to relay state.
mod board;
mod font;
mod http;
mod mqtt;
mod ota;
mod storage;
mod wifi;

use super::*;
use esp_idf_svc::{
    hal::{
        gpio::{PinDriver, Pull},
        i2c::{I2cConfig, I2cDriver},
        peripherals::Peripherals,
        units::FromValueType,
    },
    ota::{EspOta, SlotState},
};
use esp_idf_sys as sys;
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering::Relaxed},
        mpsc::{SyncSender, sync_channel},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use storage::Nvs;

#[derive(Default)]
struct Status {
    recovery: AtomicBool,
    connected: AtomicBool,
    online: AtomicBool,
    oled: AtomicBool,
    expander: AtomicBool,
    started: AtomicBool,
    http_listening: AtomicBool,
    pending: AtomicBool,
    ota: AtomicI32,
    rssi: AtomicI32,
    stack: AtomicU32,
    address: Mutex<Option<std::net::IpAddr>>,
    ap: OnceLock<(String, String)>,
}

struct Device {
    relay: Mutex<Relay<Nvs>>,
    id: String,
    restricted: bool,
    slot: String,
    built: String,
    flash_size: u32,
    status: Status,
    commands: SyncSender<Action>,
    request_ap: AtomicBool,
    last_activity: AtomicU32,
    broker_changed: AtomicBool,
    reboot: AtomicBool,
}

fn millis() -> u64 {
    unsafe { sys::esp_timer_get_time() as u64 / 1000 }
}
fn seconds() -> u64 {
    millis() / 1000
}
fn wait(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}
fn utc() -> Option<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    (now > 1_700_000_000).then_some(now)
}

impl Device {
    fn with<T>(&self, f: impl FnOnce(&mut Relay<Nvs>) -> T) -> T {
        f(&mut self.relay.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn ip(&self) -> String {
        if self.status.recovery.load(Relaxed) {
            return "10.42.42.1".into();
        }
        self.status
            .address
            .lock()
            .ok()
            .and_then(|v| *v)
            .map_or_else(|| "offline".into(), |ip| ip.to_string())
    }

    fn metrics(&self) -> serde_json::Value {
        let s = &self.status;
        json!({
            "restricted":self.restricted as u8, "idf":idf_version(), "board":MODEL,
            "slot":self.slot, "reset":unsafe{sys::esp_reset_reason()},
            "flash_bytes":self.flash_size,"psram_bytes":unsafe{sys::esp_psram_get_size()},
            "internal_free":unsafe{sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL)},
            "heap_min":unsafe{sys::esp_get_minimum_free_heap_size()},"stack_min":s.stack.load(Relaxed),
            "ip":self.ip(),"rssi_dbm":s.rssi.load(Relaxed),"wifi":s.connected.load(Relaxed) as u8,
            "mqtt":s.online.load(Relaxed) as u8,"oled":s.oled.load(Relaxed) as u8,
            "expander":s.expander.load(Relaxed) as u8,"ota":s.ota.load(Relaxed),
            "commit":env!("RELAY_COMMIT"),"build":self.built
        })
    }

    fn schedule(self: &Arc<Self>, action: Action) -> bool {
        match action {
            Action::None => (),
            Action::Broker => self.broker_changed.store(true, Relaxed),
            Action::Restart => self.reboot.store(true, Relaxed),
            Action::Ota(url) => return ota::start(self.clone(), url),
            job => return self.commands.try_send(job).is_ok(),
        }
        true
    }

    fn health(&self, last: &mut [bool; 7]) {
        let s = &self.status;
        let flags = [
            s.recovery.load(Relaxed),
            s.connected.load(Relaxed),
            s.online.load(Relaxed),
            utc().is_some(),
            s.oled.load(Relaxed),
            s.ota.load(Relaxed) == 1,
            s.ota.load(Relaxed) < 0,
        ];
        if flags == *last {
            return;
        }
        self.with(|r| {
            for (index, (up, down)) in [
                ("Setup AP active", "Setup AP stopped"),
                ("Wi-Fi connected", "Wi-Fi disconnected"),
                ("Broker connected", "Broker disconnected"),
                ("Clock synchronized", "Clock unavailable"),
                ("OLED detected", "OLED unavailable"),
                ("OTA started", "OTA stopped"),
                ("OTA failed", "OTA retry"),
            ]
            .into_iter()
            .enumerate()
            {
                if last[index] != flags[index] {
                    r.event(seconds(), if flags[index] { up } else { down });
                }
            }
        });
        *last = flags;
    }
}

fn idf_version() -> String {
    format!("v{}.{}", sys::ESP_IDF_VERSION_MAJOR, sys::ESP_IDF_VERSION_MINOR)
}

pub fn run() -> anyhow::Result<()> {
    let peripherals = Peripherals::take()?;
    let mut mac = [0; 6];
    let mut flash_size = 0;
    sys::esp!(unsafe { sys::esp_efuse_mac_get_default(mac.as_mut_ptr()) })?;
    sys::esp!(unsafe { sys::esp_flash_get_size(std::ptr::null_mut(), &mut flash_size) })?;
    let id = DeviceId(mac);
    let ota = EspOta::new()?;
    let slot = ota.get_running_slot()?;
    println!(
        "Hopaganda {VERSION} IDF {} flash {flash_size} PSRAM {} slot {}",
        idf_version(),
        unsafe { sys::esp_psram_get_size() },
        slot.label
    );
    let mut maintenance = storage::maintenance().ok();
    let loaded = maintenance
        .as_mut()
        .ok_or(Error::Storage)
        .and_then(|nvs| storage::load(id, nvs));
    let restricted = loaded.is_err();
    let relay = loaded
        .or_else(|_| storage::restricted(id))
        .map_err(|_| anyhow::anyhow!("Cannot initialize recovery"))?;
    let (commands, rx) = sync_channel(4);
    let device = Arc::new(Device {
        relay: Mutex::new(relay),
        id: id.to_string(),
        restricted,
        slot: slot.label.to_string(),
        built: slot
            .firmware
            .as_ref()
            .map_or_else(String::new, |info| info.released.to_string()),
        flash_size,
        commands,
        status: Status::default(),
        request_ap: AtomicBool::new(false),
        last_activity: AtomicU32::new(0),
        broker_changed: AtomicBool::new(false),
        reboot: AtomicBool::new(false),
    });
    let s = &device.status;
    s.pending.store(slot.state == SlotState::Unverified, Relaxed);
    drop(ota);
    let user = PinDriver::input(peripherals.pins.gpio46, Pull::Floating)?;
    let bus = I2cDriver::new(
        peripherals.i2c0,
        peripherals.pins.gpio47,
        peripherals.pins.gpio48,
        &I2cConfig::new().baudrate(400.kHz().into()),
    )
    .ok();
    let mut board = board::Board::new(user, bus, s);
    let wifi = wifi::start(peripherals.modem, device.clone());
    let broker = mqtt::start(device.clone());
    let server = http::start(device.clone());
    let ready = !restricted && wifi.is_ok() && broker.is_ok() && server.is_ok();
    if !ready {
        eprintln!("Local services unavailable. Hold USER for confirmed reset.");
    }
    let watching = unsafe { sys::esp_task_wdt_add(std::ptr::null_mut()) } == sys::ESP_OK;
    let start = seconds();
    let mut previous = [false; 7];
    loop {
        if board.tick(&device, rx.try_recv().ok())
            && s.ota.load(Relaxed) != 1
            && !s.pending.load(Relaxed)
            && maintenance.as_ref().is_some_and(|n| n.set_u8("reset", 1).is_ok())
        {
            esp_idf_svc::hal::reset::restart();
        }
        device.health(&mut previous);
        s.stack.store(
            unsafe { sys::uxTaskGetStackHighWaterMark(std::ptr::null_mut()) } as u32,
            Relaxed,
        );
        if wifi.as_ref().is_ok_and(thread::JoinHandle::is_finished)
            || broker.as_ref().is_ok_and(thread::JoinHandle::is_finished)
        {
            anyhow::bail!("A supervised service stopped");
        }
        if server.as_ref().is_ok_and(thread::JoinHandle::is_finished)
            && let Ok(server) = server
        {
            server.join().map_err(|_| anyhow::anyhow!("HTTP service panicked"))??;
            anyhow::bail!("HTTP service stopped");
        }
        if s.pending.load(Relaxed) && seconds() - start >= 8 {
            let mut ota = EspOta::new()?;
            if cfg!(rollback_probe)
                || !ready
                || !s.started.load(Relaxed)
                || !s.http_listening.load(Relaxed)
                || ota.mark_running_slot_valid().is_err()
            {
                return Err(ota.mark_running_slot_invalid_and_reboot().into());
            }
            s.pending.store(false, Relaxed);
        }
        if device.reboot.load(Relaxed) && s.ota.load(Relaxed) != 1 {
            wait(1000);
            esp_idf_svc::hal::reset::restart();
        }
        if watching {
            unsafe { sys::esp_task_wdt_reset() };
        }
        wait(30);
    }
}

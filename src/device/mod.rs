// SPDX-License-Identifier: MIT
//! ESP32-S3 services. Each task owns its driver, with short, serialized access to relay state.
mod ble;
mod board;
mod enroll;
mod http;
mod https;
mod mqtt;
mod ota;
mod package;
mod radio;
mod radio_patch;
mod storage;
mod tls;
mod upload;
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
use hopaganda_render::Profile as Panel;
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

/// The zlib compressor keeps a 64 KiB buffer inline and builds on the stack: over 64 KiB on Linux, more on Xtensa.
/// Short-lived render tasks therefore get a generous stack in PSRAM, never internal RAM.
const RENDER_STACK: usize = 256 * 1024;

/// Where a task's stack lives. A PSRAM stack must never be in use while the flash cache is disabled, so a job on one
/// never writes flash: no NVS or OTA, directly or through the relay lock. Render jobs take no lock at all; the package
/// fetch calls only the relay methods marked as RAM-only and leaves writing to a task of its own.
#[derive(Clone, Copy, PartialEq)]
enum StackIn {
    Internal,
    Psram,
}

/// The priority of a Rust thread on ESP-IDF, for the tasks started here as well.
const TASK_PRIORITY: u32 = 5;
/// FreeRTOS's `tskNO_AFFINITY`, a macro the bindings leave out: the task may run on either core.
const ANY_CORE: i32 = i32::MAX;

/// Run `job` once on a task of its own. Use this instead of `std::thread` for work that ends: Rust 1.100 on ESP-IDF 6.1
/// never frees the handle of a finished thread, 176 bytes of internal RAM each time. Rust releases it one round late
/// in the thread's cleanup, when ESP-IDF has already dropped the pointer to it. A task started here has no such
/// handle, as long as the job neither asks for `thread::current()` nor blocks on a channel, which does.
fn spawn_task<F: FnOnce() + Send + 'static>(
    name: &'static std::ffi::CStr,
    stack: usize,
    place: StackIn,
    job: F,
) -> std::result::Result<(), String> {
    unsafe extern "C" fn run<F: FnOnce()>(job: *mut std::ffi::c_void) {
        // Consumes the job, so everything it owns is dropped before the task ends.
        unsafe { Box::from_raw(job.cast::<F>())() };
    }
    unsafe extern "C" fn internal<F: FnOnce()>(job: *mut std::ffi::c_void) {
        unsafe {
            run::<F>(job);
            sys::vTaskDelete(std::ptr::null_mut());
        }
    }
    unsafe extern "C" fn psram<F: FnOnce()>(job: *mut std::ffi::c_void) {
        unsafe {
            run::<F>(job);
            sys::vTaskDeleteWithCaps(std::ptr::null_mut());
        }
    }
    let job = Box::into_raw(Box::new(job));
    let (name, data) = (name.as_ptr(), job.cast());
    let mut task = std::ptr::null_mut();
    let created = unsafe {
        match place {
            StackIn::Internal => sys::xTaskCreatePinnedToCore(
                Some(internal::<F>),
                name,
                stack as u32,
                data,
                TASK_PRIORITY,
                &mut task,
                ANY_CORE,
            ),
            StackIn::Psram => sys::xTaskCreatePinnedToCoreWithCaps(
                Some(psram::<F>),
                name,
                stack as u32,
                data,
                TASK_PRIORITY,
                &mut task,
                ANY_CORE,
                sys::MALLOC_CAP_SPIRAM | sys::MALLOC_CAP_8BIT,
            ),
        }
    };
    if created != 1 {
        // The task never ran, so the job is still ours.
        drop(unsafe { Box::from_raw(job) });
        return Err("The relay has no memory for another task.".into());
    }
    Ok(())
}

/// Render and compress `input` in PSRAM; `who` labels the stack report on the console.
fn render_job(
    input: RenderInput,
    revision: u64,
    panel: Panel,
    who: &'static str,
) -> impl FnOnce() -> RenderResult + Send {
    move || {
        let rendering = render(&input, revision, panel);
        let free = unsafe { sys::uxTaskGetStackHighWaterMark(std::ptr::null_mut()) };
        println!("{who}: render stack {free} of {RENDER_STACK} bytes unused");
        rendering
    }
}

type RenderResult = std::result::Result<Rendering, String>;

/// Render on a task with its stack in PSRAM and wait for it. For threads that may block.
fn render_in_psram(input: RenderInput, revision: u64, panel: Panel, who: &'static str) -> RenderResult {
    let (done, result) = sync_channel(1);
    let job = render_job(input, revision, panel, who);
    spawn_task(c"render", RENDER_STACK, StackIn::Psram, move || {
        let _ = done.send(job());
    })?;
    result.recv().map_err(|_| String::from("The render task failed."))?
}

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
    ble: AtomicBool,
    ble_links: AtomicU32,
    address: Mutex<Option<std::net::IpAddr>>,
    ap: OnceLock<(String, String)>,
    /// The latest development TLS probe result.
    tls_probe: Mutex<serde_json::Value>,
    /// The LoRa radio's state and latest link test, and the way to start one.
    radio: Mutex<radio::Report>,
    /// BOOT was pressed: ask the radio task to hear from the paired relays now.
    radio_ask: AtomicBool,
    /// Ask the board task to reset the radio.
    radio_reset: AtomicBool,
    /// Ask the board task to hold the radio in reset.
    radio_rest: AtomicBool,
    /// Whether the radio may run: the configuration asks for it, or somebody is pairing this relay over LoRa.
    radio_wanted: AtomicBool,
    /// Uptime of the latest answer from an NTP server, in seconds; 0 before the first.
    ntp_at: AtomicU32,
    /// This remote relay has been in touch with its bridge since the start.
    bridge_heard: AtomicBool,
    /// It has reached that bridge now or in an earlier run, so it needs no Wi-Fi.
    bridge_known: AtomicBool,
    /// The radio task took over other pairings: the main task looks up the bridge again.
    pairing_changed: AtomicBool,
    /// Connected to the Service Wi-Fi, and the uptime second when nothing was left to fetch there; 0 for never.
    visiting: AtomicBool,
    visit_done_at: AtomicU32,
    /// The latest firmware download failed on the way.
    download_failed: AtomicBool,
    /// The firmware download under way, for the screen: 0 for none, else what it is and how far.
    progress: AtomicU32,
    radio_commands: OnceLock<SyncSender<crate::radio::RadioTest>>,
    /// Changed LoRa pairings, for the radio task to take over.
    radio_links: Mutex<Option<Vec<crate::lora::LinkConfig>>>,
    /// A record that came over LoRa, for the main task to store: the radio task's stack is in PSRAM, which is out of
    /// reach during a flash write.
    radio_inbox: Mutex<radio::Inbox>,
    /// Lowest unused stack seen on the ESP-MQTT task and the broker thread, in bytes; 0 until measured.
    mqtt_stack: AtomicU32,
    broker_stack: AtomicU32,
}

struct Device {
    /// Boxed: the relay is a few KiB, and building the device must not hold copies of it on the main stack.
    relay: Mutex<Box<Relay<Nvs>>>,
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
    /// A page preview is rendering; one at a time.
    previewing: AtomicBool,
    /// The flash partition for a display firmware package, on relays that have one.
    package_room: Option<&'static package::Room>,
    /// A display firmware package is being fetched, or read from flash at start.
    fetching_package: AtomicBool,
    /// Uptime second after which a failed package fetch may run again.
    package_retry_at: AtomicU32,
}

/// How long a new image must run before it is confirmed. Past the start of the LoRa radio, so that a crash there still
/// goes back to the previous image.
const TRIAL_S: u64 = 15;
/// How long a new image of a remote relay may take to reach the bridge the previous one reached. Nobody may be near to
/// help one that cannot, so it goes back.
const BRIDGE_TRIAL_S: u64 = 30 * 60;

/// What [`Status::progress`] is about; the percentage is added.
const RELAY_FIRMWARE: u32 = 1000;
const DISPLAY_FIRMWARE: u32 = 2000;

fn millis() -> u64 {
    unsafe { sys::esp_timer_get_time() as u64 / 1000 }
}
fn seconds() -> u64 {
    millis() / 1000
}
fn wait(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}
/// Whether a firmware download may start now. A download fills the Wi-Fi receive buffers, which live in internal
/// RAM: on its own an HTTPS download left about 25 KiB of it free, but at start, overlapping the MQTT handshake, the
/// revision check and a BLE visit, it left 7.7 KiB. So a download waits for the broker session, or a minute after
/// start when the broker stays away, and for any other download or Politburo request to finish.
fn download_quiet(d: &Device, start: u64) -> bool {
    let s = &d.status;
    // A remote relay has no broker session to wait for.
    (s.online.load(Relaxed) || seconds() >= start + 60 || d.with(|r| r.via_bridge()))
        && !d.fetching_package.load(Relaxed)
        && s.ota.load(Relaxed) != 1
        && !upload::running()
}

fn utc() -> Option<u64> {
    utc_ms().map(|ms| ms / 1000)
}
/// Calendar time in milliseconds, once NTP or a LoRa bridge has set the clock.
fn utc_ms() -> Option<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
    (now > 1_700_000_000_000).then_some(now)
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
            "internal_min":unsafe{sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_INTERNAL)},
            "internal_largest":unsafe{sys::heap_caps_get_largest_free_block(sys::MALLOC_CAP_INTERNAL)},
            "psram_free":unsafe{sys::heap_caps_get_free_size(sys::MALLOC_CAP_SPIRAM)},
            "psram_min":unsafe{sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_SPIRAM)},
            "heap_min":unsafe{sys::esp_get_minimum_free_heap_size()},"stack_min":s.stack.load(Relaxed),
            "ip":self.ip(),"rssi_dbm":s.rssi.load(Relaxed),"wifi":s.connected.load(Relaxed) as u8,
            "mqtt":s.online.load(Relaxed) as u8,"oled":s.oled.load(Relaxed) as u8,
            "expander":s.expander.load(Relaxed) as u8,"ota":s.ota.load(Relaxed),"pending":s.pending.load(Relaxed) as u8,
            "ble":s.ble.load(Relaxed) as u8,"ble_links":s.ble_links.load(Relaxed),
            "commit":env!("RELAY_COMMIT"),"build":self.built,
            "mqtt_stack_min":s.mqtt_stack.load(Relaxed),"broker_stack_min":s.broker_stack.load(Relaxed),
            "tls_probe":s.tls_probe.lock().map(|v| v.clone()).unwrap_or_default(),
            "radio":s.radio.lock().map(|v| v.json()).unwrap_or_default()
        })
    }

    fn schedule(self: &Arc<Self>, action: Action) -> bool {
        match action {
            Action::None => (),
            Action::Broker => self.broker_changed.store(true, Relaxed),
            Action::Restart => self.reboot.store(true, Relaxed),
            Action::Ota(update) => return ota::start(self.clone(), update),
            Action::TlsProbe(probe) => return tls::start(self.clone(), probe),
            Action::Enroll => return enroll::start(self.clone()),
            Action::RadioLinks(links) => {
                *self.status.radio_links.lock().unwrap_or_else(|e| e.into_inner()) = Some(links);
            }
            Action::RadioTest(test) => {
                return self
                    .status
                    .radio_commands
                    .get()
                    .is_some_and(|c| c.try_send(test).is_ok());
            }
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

/// The running image's short build: the first four bytes of its ELF SHA-256, as the ESP-IDF boot log prints it.
fn running_build() -> Option<String> {
    // SAFETY: ESP-IDF returns a pointer to the running app's static description, or null.
    let description = unsafe { sys::esp_app_get_description().as_ref() }?;
    Some(
        description.app_elf_sha256[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
    )
}

fn idf_version() -> String {
    format!("v{}.{}", sys::ESP_IDF_VERSION_MAJOR, sys::ESP_IDF_VERSION_MINOR)
}

pub fn run() -> anyhow::Result<()> {
    let peripherals = Peripherals::take()?;
    // The OLED first, so a start that stops anywhere later still shows on the board.
    let mut bus = I2cDriver::new(
        peripherals.i2c0,
        peripherals.pins.gpio47,
        peripherals.pins.gpio48,
        &I2cConfig::new().baudrate(400.kHz().into()),
    )
    .ok();
    let started = bus.as_mut().and_then(board::starting);
    // Its chip select first: left floating, the radio took noise for a command while it started.
    let mut select = PinDriver::output(peripherals.pins.gpio40)?;
    select.set_high()?;
    // The radio stays in reset unless the configuration asks for LoRa: most relays have no antenna for it.
    if !bus.as_mut().is_some_and(|bus| board::hold_radio(bus).is_ok()) {
        eprintln!("Radio: cannot be held in reset");
    }
    let mut mac = [0; 6];
    let mut flash_size = 0;
    sys::esp!(unsafe { sys::esp_efuse_mac_get_default(mac.as_mut_ptr()) })?;
    sys::esp!(unsafe { sys::esp_flash_get_size(std::ptr::null_mut(), &mut flash_size) })?;
    let mut maintenance = storage::maintenance().ok();
    // A relay restored as the replacement of another runs as that one: same device ID, MAC addresses and BLE
    // identity, so its displays and network know it. Set before Wi-Fi and BLE derive their addresses.
    let adopted = maintenance.as_ref().and_then(storage::identity);
    if let Some(identity) = adopted {
        match sys::esp!(unsafe { sys::esp_base_mac_addr_set(identity.0.as_ptr()) }) {
            Ok(()) => {
                println!("Running as relay {identity}, replacing hardware {}", DeviceId(mac));
                mac = identity.0;
            }
            Err(e) => eprintln!("Cannot take over identity {identity}: {e}"),
        }
    }
    let id = DeviceId(mac);
    let ota = EspOta::new()?;
    let slot = ota.get_running_slot()?;
    let build = running_build();
    println!(
        "Hopaganda {VERSION} build {} IDF {} flash {flash_size} PSRAM {} slot {}",
        build.as_deref().unwrap_or("unknown"),
        idf_version(),
        unsafe { sys::esp_psram_get_size() },
        slot.label
    );
    let loaded = maintenance
        .as_mut()
        .ok_or(Error::Storage)
        .and_then(|nvs| storage::load(id, nvs))
        .map(Box::new);
    let restricted = loaded.is_err();
    if let Err(error) = &loaded {
        eprintln!("Relay record unavailable ({error:?}); running restricted with defaults");
    }
    let mut relay = loaded
        .or_else(|_| storage::restricted(id).map(Box::new))
        .map_err(|_| anyhow::anyhow!("Cannot initialize recovery"))?;
    relay.build = build;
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
        previewing: AtomicBool::new(false),
        package_room: package::Room::open().map(|room| &*Box::leak(Box::new(room))),
        fetching_package: AtomicBool::new(false),
        package_retry_at: AtomicU32::new(0),
    });
    let s = &device.status;
    s.pending.store(slot.state == SlotState::Unverified, Relaxed);
    if slot.state == SlotState::Unverified {
        println!("Firmware image on trial: confirming in {TRIAL_S} s if healthy, else rolling back");
    }
    // An image from Politburo that did not confirm itself left the bootloader here.
    let on_trial = slot.state == SlotState::Unverified;
    device.with(|r| r.relay_image_booted(&slot.label, on_trial, seconds()));
    drop(ota);
    package::load(device.clone());
    let user = PinDriver::input(peripherals.pins.gpio46, Pull::Floating)?;
    // BOOT too is an ordinary button once the chip has started.
    let boot = PinDriver::input(peripherals.pins.gpio0, Pull::Up)?;
    let mut board = board::Board::new((user, boot), bus, s, started);
    // The bridge this relay is paired with, by the mark of the pairing, and whether an earlier run reached it.
    let mut bridge = device.with(|r| r.bridge_mark());
    let reached = bridge.is_some() && maintenance.as_ref().and_then(storage::reached_bridge) == bridge;
    s.bridge_known.store(reached, Relaxed);
    let wifi = wifi::start(peripherals.modem, device.clone());
    let broker = mqtt::start(device.clone());
    let server = http::start(device.clone());
    // Displays are only served with readable settings; a restricted relay could not tell its displays apart.
    if !restricted && let Err(e) = ble::start(device.clone()) {
        eprintln!("BLE unavailable: {e:#}");
    }
    let mut pins = Some(radio::Pins {
        spi: peripherals.spi2,
        sclk: peripherals.pins.gpio4,
        miso: peripherals.pins.gpio5,
        mosi: peripherals.pins.gpio6,
        busy: peripherals.pins.gpio7,
        select,
        interrupt: peripherals.pins.gpio45,
    });
    let mut radio_enabled = !restricted && device.with(|r| r.radio_enabled());
    if radio_enabled {
        let links = device.with(|r| r.radio_links());
        *s.radio_links.lock().unwrap_or_else(|e| e.into_inner()) = Some(links);
    } else {
        println!("Radio: off");
    }
    let ready = !restricted && wifi.is_ok() && broker.is_ok() && server.is_ok();
    if !ready {
        eprintln!("Local services unavailable. Hold USER for confirmed reset.");
    }
    let watching = unsafe { sys::esp_task_wdt_add(std::ptr::null_mut()) } == sys::ESP_OK;
    let start = seconds();
    let mut previous = [false; 7];
    let mut package_check = 0;
    let mut backup_check = 0;
    let mut settings_restart = None;
    let mut waiting_for_bridge = false;
    loop {
        // Requests to Politburo and the relay image it assigns; the core decides whether one is due.
        if seconds() >= backup_check {
            backup_check = seconds() + 10;
            upload::check(&device);
            device.with(|r| r.check_radio_backup(seconds()));
            if s.connected.load(Relaxed)
                && utc().is_some()
                && download_quiet(&device, start)
                && let Some(fetch) = device.with(|r| r.relay_image_due(seconds()))
            {
                ota::start_central(device.clone(), fetch);
            }
        }
        // A written image waits until no display is connected or fetching firmware.
        let links = s.ble_links.load(Relaxed);
        if !device.fetching_package.load(Relaxed) && device.with(|r| r.take_relay_image_restart(links, seconds())) {
            println!("OTA: restarting into the relay image from Politburo");
            if s.online.load(Relaxed) {
                // The broker session reports, publishes offline and restarts.
                device.with(|r| r.intake.restart_wanted = true);
            } else {
                device.reboot.store(true, Relaxed);
            }
        }
        radio::store_record(&device);
        if let Some(links) = device.with(|r| r.store_radio_pairing(millis())) {
            println!("Radio: paired over LoRa");
            radio_enabled = true;
            *s.radio_links.lock().unwrap_or_else(|e| e.into_inner()) = Some(links);
        }
        let wanted = !restricted && (radio_enabled || device.with(|r| r.radio_pairing_open(millis())));
        s.radio_wanted.store(wanted, Relaxed);
        if wanted && let Some(pins) = pins.take() {
            radio::start(device.clone(), pins);
        }
        // Settings that came over LoRa and need a restart. Give the bridge time to send the rest and hear about them.
        if device.with(|r| r.via_bridge() && std::mem::take(&mut r.intake.restart_wanted)) {
            settings_restart = Some(seconds() + 20);
        }
        if settings_restart.is_some_and(|at| seconds() >= at) {
            println!("Restarting for settings from Politburo");
            device.reboot.store(true, Relaxed);
        }
        // Fetch display firmware once the network is up, after a URL change or on request from the page.
        if seconds() >= package_check {
            package_check = seconds() + 1;
            if s.connected.load(Relaxed)
                && download_quiet(&device, start)
                && let Some(source) = device.with(|r| {
                    let asked = r.display_firmware_refetch();
                    r.display_firmware_fetch()
                        .filter(|_| asked || seconds() >= u64::from(device.package_retry_at.load(Relaxed)))
                })
                // Politburo's certificate is checked against the clock.
                && (matches!(source, PackageSource::Url(_)) || utc().is_some())
            {
                package::start(device.clone(), source);
            }
        }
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
        if s.pairing_changed.swap(false, Relaxed) {
            let mark = device.with(|r| r.bridge_mark());
            if mark != bridge {
                bridge = mark;
                s.bridge_known.store(false, Relaxed);
            }
        }
        let bridge_heard = s.bridge_heard.load(Relaxed);
        if let Some(mark) = bridge.filter(|_| bridge_heard && !s.bridge_known.load(Relaxed)) {
            // Written once for each pairing.
            s.bridge_known.store(true, Relaxed);
            if maintenance
                .as_mut()
                .and_then(|n| storage::set_reached_bridge(n, mark).ok())
                .is_none()
            {
                eprintln!("Cannot note that the bridge was reached");
            }
        }
        let trial = seconds() - start;
        if s.pending.load(Relaxed) && trial >= TRIAL_S {
            let healthy = !cfg!(rollback_probe) && ready && s.started.load(Relaxed) && s.http_listening.load(Relaxed);
            let missing = s.bridge_known.load(Relaxed) && !bridge_heard;
            if healthy && missing && trial < BRIDGE_TRIAL_S {
                if !waiting_for_bridge {
                    waiting_for_bridge = true;
                    println!(
                        "Firmware image on trial: waiting up to {} min for the bridge",
                        BRIDGE_TRIAL_S / 60
                    );
                }
            } else {
                let mut ota = EspOta::new()?;
                if !healthy || missing || ota.mark_running_slot_valid().is_err() {
                    eprintln!(
                        "Firmware image {}: rolling back",
                        if healthy && missing {
                            "cannot reach the bridge"
                        } else {
                            "unhealthy"
                        }
                    );
                    return Err(ota.mark_running_slot_invalid_and_reboot().into());
                }
                s.pending.store(false, Relaxed);
                println!("Firmware image confirmed");
                let done = device.with(|r| {
                    r.relay_image_confirmed(&device.slot, seconds()) && r.via_bridge() && r.service_wifi().is_none()
                });
                if done {
                    s.visit_done_at.store(seconds() as u32, Relaxed);
                }
            }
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

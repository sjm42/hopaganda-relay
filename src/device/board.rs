// SPDX-License-Identifier: MIT
use super::*;
use crate::{lora::Role, managed::Mode};
use esp_idf_svc::hal::gpio::Input;
use sys::EspError;

const EXPANDER: u8 = 0x21;
const OLED: u8 = 0x3d;
const LED: u8 = 1 << 6;
const RESET: u8 = 1 << 5;
const POWER: u8 = 1 << 3;
/// The LR2021's reset, active low, on the expander's second port.
const RADIO_RESET: u8 = 1 << 3;
const UNUSED: u8 = (1 << 1) | (1 << 2) | (1 << 4);
/// I2C transaction timeout in ticks (1 ms). The I2C interrupt is not IRAM-safe, so a flash erase or write elsewhere
/// (OTA, NVS) delays it: at 80 ms an OLED write timed out during such a write and the OLED had to be started again. A
/// 64 KiB block erase takes up to a few hundred milliseconds. A missing device answers with a NACK at once, so this
/// only bounds a stalled bus.
const BUS_TIMEOUT: u32 = 500;

type BusResult = std::result::Result<(), EspError>;

/// How often a missing OLED is started again: a cold power-up can leave it unready at boot. After a minute of
/// failures, once a minute, since each attempt holds the board loop for a quarter of a second.
const RETRY_MS: u64 = 5000;
const SLOW_RETRY_MS: u64 = 60_000;

pub(super) struct Board {
    user: PinDriver<'static, Input>,
    boot: PinDriver<'static, Input>,
    bus: Option<I2cDriver<'static>>,
    outputs: u8,
    state: Screen,
    /// When to start the OLED again while it is unavailable, and how many starts failed in a row.
    retry_at: u64,
    failures: u32,
}

/// How long BOOT must be held to ask for pairing over LoRa, and how long the question about the antenna waits.
const BOOT_HOLD_MS: u64 = 3000;
const ANTENNA_MS: u64 = 15_000;

/// A button without its bounces.
#[derive(Default)]
struct Button {
    raw: bool,
    pressed: bool,
    edge: u64,
    began: u64,
}

impl Button {
    /// Whether it was just pressed or let go.
    fn changed(&mut self, down: bool, now: u64) -> bool {
        if self.raw != down {
            self.raw = down;
            self.edge = now;
        }
        if now - self.edge < 50 || down == self.pressed {
            return false;
        }
        self.pressed = down;
        if down {
            self.began = now;
        }
        true
    }
}

#[derive(Default)]
struct Screen {
    user: Button,
    boot: Button,
    /// This press of BOOT has had its effect.
    boot_done: bool,
    /// Until then another press of BOOT says that there is a LoRa antenna.
    antenna: u64,
    /// Why BOOT did nothing, and until when that is shown.
    refused: (&'static str, u64),
    confirm: u64,
    awake: u64,
    identify: u64,
    check: u64,
    /// The LED flashes until then after the default changed.
    blink_until: u64,
    last: u64,
    sleeping: bool,
    previous: String,
    pattern: bool,
}

/// The first sign of life, before storage, Wi-Fi or BLE: the version and "starting" on the OLED, with the console
/// it was built with. Returns the expander outputs once the OLED is up, for [`Board::new`].
#[allow(unexpected_cfgs)]
pub(super) fn starting(bus: &mut I2cDriver<'_>) -> Option<u8> {
    let console = if cfg!(esp_idf_esp_console_usb_serial_jtag) {
        "USB"
    } else {
        "UART, USB out"
    };
    let mut outputs = 0;
    initialize(bus, &mut outputs, &Status::default()).ok()?;
    draw(
        bus,
        &format!("Hopaganda {VERSION}\nstarting...\n\nconsole {console}"),
        false,
    )
    .ok()?;
    Some(outputs)
}

impl Board {
    /// `started` holds the expander outputs when [`starting`] brought the OLED up already.
    pub fn new(
        (user, boot): (PinDriver<'static, Input>, PinDriver<'static, Input>),
        mut bus: Option<I2cDriver<'static>>,
        s: &Status,
        started: Option<u8>,
    ) -> Self {
        let mut outputs = 0;
        let mut failures = 0;
        if let Some(early) = started {
            outputs = early;
            s.expander.store(true, Relaxed);
            s.oled.store(true, Relaxed);
        } else if let Some(i2c) = &mut bus {
            match initialize(i2c, &mut outputs, s) {
                Ok(()) => s.oled.store(true, Relaxed),
                Err(e) => {
                    failures = 1;
                    warnln!("OLED: start failed ({e}); trying again every {} s", RETRY_MS / 1000);
                }
            }
        }
        Self {
            user,
            boot,
            bus,
            outputs,
            state: Screen::default(),
            retry_at: millis() + RETRY_MS,
            failures,
        }
    }

    /// Start the OLED again after a failed start or write. Logs the first failure in a row and the recovery.
    fn restart_oled(&mut self, now: u64, s: &Status) {
        let Some(bus) = &mut self.bus else {
            return;
        };
        if s.oled.load(Relaxed) || now < self.retry_at {
            return;
        }
        self.retry_at = now + if self.failures < 12 { RETRY_MS } else { SLOW_RETRY_MS };
        match initialize(bus, &mut self.outputs, s) {
            Ok(()) => {
                match self.failures {
                    0 => println!("OLED: started again"),
                    n => println!("OLED: started after {n} failed attempts"),
                }
                self.failures = 0;
                s.oled.store(true, Relaxed);
                // Draw from scratch: the panel lost what it showed, and it is switched on.
                self.state.previous.clear();
                self.state.sleeping = false;
                self.state.awake = now;
            }
            Err(e) => {
                if self.failures == 0 {
                    warnln!("OLED: start failed ({e}); trying again every {} s", RETRY_MS / 1000);
                }
                self.failures += 1;
            }
        }
    }

    pub fn tick(&mut self, d: &Device, action: Option<Action>) -> bool {
        let now = millis();
        let screen = &mut self.state;
        // USER is active high: R92 pulls GPIO46 down and the switch connects it to 3V3 through R110 (schematic V1.0,
        // sheet 9). BOOT on GPIO0 is the opposite.
        if screen.button(self.user.is_high(), now, d) {
            return true;
        }
        if !d.restricted {
            screen.boot(self.boot.is_low(), now, d);
        }
        if let Some(action) = action {
            screen.awake = now;
            match action {
                Action::Identify => screen.identify = now + 30000,
                Action::SelfTest => screen.check = now + 5000,
                _ => (),
            }
        }
        if now - screen.last < 200 {
            return false;
        }
        self.restart_oled(now, &d.status);
        if d.status.radio_reset.swap(false, Relaxed)
            && let Some(bus) = &mut self.bus
            && let Err(e) = reset_radio(bus)
        {
            eprintln!("Radio: reset failed ({e})");
        }
        if d.status.radio_rest.swap(false, Relaxed)
            && let Some(bus) = &mut self.bus
            && let Err(e) = hold_radio(bus)
        {
            eprintln!("Radio: cannot be held in reset ({e})");
        }
        let screen = &mut self.state;
        screen.last = now;
        if let Some(bus) = &mut self.bus {
            let s = &d.status;
            let timeout = d.with(|r| {
                if r.content_changed {
                    r.content_changed = false;
                    screen.blink_until = now + 500;
                }
                r.state.settings.oled_timeout
            });
            let led = if screen.confirm > now {
                now % 400 < 200
            } else if screen.identify > now {
                now % 800 < 400
            } else if s.recovery.load(Relaxed) {
                matches!(now%2000,0..200|400..600)
            } else if !s.connected.load(Relaxed) && !s.bridge_heard.load(Relaxed) {
                now % 2000 < 800
            } else {
                screen.blink_until > now
            };
            if s.expander.load(Relaxed) && led == (self.outputs & LED != 0) {
                self.outputs ^= LED;
                s.expander
                    .store(bus.write(EXPANDER, &[2, self.outputs], BUS_TIMEOUT).is_ok(), Relaxed);
            }
            if s.oled.load(Relaxed)
                && let Err(e) = screen.show(bus, d, now, timeout)
            {
                warnln!("OLED: write failed ({e}); starting it again");
                s.oled.store(false, Relaxed);
                if s.recovery.load(Relaxed) {
                    d.print_setup();
                }
            }
        }
        false
    }
}

/// Hold the LoRa radio in reset, where it can neither send nor listen.
pub(super) fn hold_radio(bus: &mut I2cDriver<'_>) -> BusResult {
    let mut output = [0];
    let mut direction = [0];
    bus.write_read(EXPANDER, &[3], &mut output, BUS_TIMEOUT)?;
    bus.write_read(EXPANDER, &[7], &mut direction, BUS_TIMEOUT)?;
    bus.write(EXPANDER, &[3, output[0] & !RADIO_RESET], BUS_TIMEOUT)?;
    bus.write(EXPANDER, &[7, direction[0] & !RADIO_RESET], BUS_TIMEOUT)
}

/// Reset the LoRa radio and let it start.
pub(super) fn reset_radio(bus: &mut I2cDriver<'_>) -> BusResult {
    hold_radio(bus)?;
    wait(10);
    let mut output = [0];
    bus.write_read(EXPANDER, &[3], &mut output, BUS_TIMEOUT)?;
    bus.write(EXPANDER, &[3, output[0] | RADIO_RESET], BUS_TIMEOUT)?;
    wait(50);
    Ok(())
}

fn initialize(bus: &mut I2cDriver<'_>, outputs: &mut u8, s: &Status) -> BusResult {
    let mut previous = [0];
    let mut direction = [0];
    bus.write_read(EXPANDER, &[2], &mut previous, BUS_TIMEOUT)?;
    bus.write_read(EXPANDER, &[6], &mut direction, BUS_TIMEOUT)?;
    *outputs = (previous[0] & !(UNUSED | RESET | POWER)) | LED;
    bus.write(EXPANDER, &[2, *outputs], BUS_TIMEOUT)?;
    bus.write(
        EXPANDER,
        &[6, direction[0] & !(UNUSED | RESET | POWER | LED)],
        BUS_TIMEOUT,
    )?;
    s.expander.store(true, Relaxed);
    // Generous waits: after a cold power-up the panel needs longer than after a reset with power kept.
    for (bit, delay) in [(POWER, 150), (RESET, 100)] {
        *outputs |= bit;
        bus.write(EXPANDER, &[2, *outputs], BUS_TIMEOUT)?;
        wait(delay);
    }
    bus.write(
        OLED,
        &[
            0, 0xae, 0xd5, 0x80, 0xa8, 63, 0xd3, 0, 0x40, 0xad, 0x8b, 0xa1, 0xc8, 0xda, 0x12, 0x81, 0x80, 0xd9, 0x22,
            0xdb, 0x35, 0xa4, 0xa6, 0xaf,
        ],
        BUS_TIMEOUT,
    )
}

impl Screen {
    fn button(&mut self, down: bool, now: u64, d: &Device) -> bool {
        if !self.user.changed(down, now) {
            return false;
        }
        self.awake = now;
        let held = now - self.user.began;
        if down {
            // Nothing yet: what it means depends on how long it is held.
        } else if self.confirm > now {
            self.confirm = 0;
            return true;
        } else if held >= 10000 {
            self.confirm = now + 8000;
        } else if held >= 3000 {
            d.request_ap.store(true, Relaxed);
        }
        false
    }

    /// BOOT pairs this relay with a bridge over LoRa: hold it for three seconds, then press it once more to say that an
    /// antenna is attached. Held during the pairing it ends that. A shorter press asks the paired relays to answer now
    /// and does nothing without any: it never starts the radio.
    fn boot(&mut self, down: bool, now: u64, d: &Device) {
        let changed = self.boot.changed(down, now);
        if changed && self.boot.pressed {
            self.boot_done = self.antenna > now;
            if self.boot_done {
                self.antenna = 0;
                self.awake = now;
                println!("BOOT: LoRa antenna confirmed, pairing");
                if let Err(e) = d.with(|r| r.start_radio_pairing(Role::Remote, now)) {
                    self.refuse(e, now);
                }
            }
        }
        if changed && !self.boot.pressed && !self.boot_done && d.can_ask_radio(now) {
            self.awake = now;
            d.status.radio_ask.store(true, Relaxed);
            println!("BOOT: asking the paired relays over LoRa");
        }
        if !self.boot.pressed || self.boot_done || now - self.boot.began < BOOT_HOLD_MS {
            return;
        }
        self.boot_done = true;
        self.awake = now;
        let refused = d.with(|r| {
            if r.radio_pairing_open(now) {
                r.stop_radio_pairing();
                return None;
            }
            Some(r.can_pair_radio(Role::Remote))
        });
        match refused {
            None => println!("BOOT: pairing over LoRa ended"),
            Some(Ok(())) => self.antenna = now + ANTENNA_MS,
            Some(Err(e)) => self.refuse(e, now),
        }
    }

    fn refuse(&mut self, e: Error, now: u64) {
        let why = match e {
            Error::Paired => "This relay is paired\nover LoRa already.\nEnd that on its page.",
            Error::Managed => "Politburo manages\nthis relay.",
            _ => "It cannot start.",
        };
        warnln!("BOOT: no pairing over LoRa: {e:?}");
        self.refused = (why, now + 8000);
    }

    fn show(&mut self, bus: &mut I2cDriver<'_>, d: &Device, now: u64, timeout: u32) -> BusResult {
        let s = &d.status;
        let recovery = s.recovery.load(Relaxed);
        let suffix = &d.id[6..];
        // An enrollment wakes the screen: its code is for whoever stands at the relay.
        let (enrollment, enrolling) = d.with(|r| (r.enrollment_screen(suffix, seconds()), r.enrolling(seconds())));
        let visit = d.visit_screen();
        let pairing = d.with(|r| r.radio_pairing_screen(now));
        if enrollment.is_some() || enrolling.is_some() || visit.is_some() || pairing.is_some() {
            self.awake = now;
        }
        let sleep = timeout > 0
            && now - self.awake >= u64::from(timeout) * 1000
            && !recovery
            && [self.confirm, self.identify, self.check, self.antenna, self.refused.1]
                .iter()
                .all(|&end| end <= now);
        if sleep != self.sleeping {
            bus.write(OLED, &[0, if sleep { 0xae } else { 0xaf }], BUS_TIMEOUT)?;
            self.sleeping = sleep;
        }
        if sleep {
            return Ok(());
        }
        let status = if self.confirm > now {
            "FACTORY RESET?\nPress USER again\nor wait to cancel".into()
        } else if self.antenna > now {
            "PAIR OVER LORA?\n\nPress BOOT again if a\nLoRa ANTENNA is\nattached.\n\nOr wait to cancel".into()
        } else if self.refused.1 > now {
            format!("PAIR OVER LORA\n\n{}", self.refused.0)
        } else if let Some(screen) = pairing {
            screen
        } else if d.restricted || recovery && self.identify <= now {
            let heading = if d.restricted {
                "Storage error\nHold USER 10s\nfor reset"
            } else {
                "Setup Wi-Fi"
            };
            // A configured relay can leave the recovery AP; a virgin board stays until it has a network.
            let leave = if !d.restricted && d.with(|r| !r.state.settings.profiles.is_empty()) {
                "\n\nHold USER 3s\nto leave"
            } else {
                ""
            };
            match s.ap.get() {
                Some((name, pass)) if recovery => format!("{heading}\n{name}\n{pass}\nhttp://10.42.42.1{leave}"),
                _ => heading.into(),
            }
        } else if let Some(screen) = enrollment {
            screen
        } else if let Some(screen) = visit {
            screen
        } else if let Some(code) = enrolling {
            format!("Enroll a display\nCode {code:06}\n\nPress green on\nthe display\n\nHopaganda-{suffix}")
        } else if self.identify > now {
            format!("Identify\nHopaganda-{suffix}\n{}", d.ip())
        } else {
            let (count, mode, bridge, waits) = d.with(|r| {
                let bridge = r.via_bridge().then(|| r.radio_bridge()).flatten();
                (r.display_count(), r.mode(), bridge, r.service_wifi())
            });
            let mode = match mode {
                Mode::Managed => "\n\n* MANAGED *",
                Mode::Revoked => "\n\n* REVOKED *",
                _ => "",
            };
            let plural = if count == 1 { "" } else { "s" };
            let ble = if s.ble.load(Relaxed) { "" } else { ", no BLE" };
            let link = s.radio.lock().unwrap_or_else(|e| e.into_inner()).screen();
            if let Some(bridge) = bridge {
                let link = link.unwrap_or_else(|| format!("Looking for {}", bridge.peer.get(6..).unwrap_or_default()));
                // Eight lines are all there is.
                let waits = waits.map_or(mode.into(), |wifi| format!("\nFirmware waits for\n{}", wifi.ssid));
                format!("Hopaganda {VERSION}\n{suffix}\n{link}\n{count} display{plural}{ble}{waits}")
            } else {
                let mode = match link {
                    Some(link) => format!("\n{link}{}", mode.replacen('\n', "", 1)),
                    None => mode.into(),
                };
                format!(
                    "Hopaganda {VERSION}\n{suffix}\n{}\nWi-Fi {} dBm\nMQTT {}\n{count} display{plural}{ble}{mode}",
                    d.ip(),
                    s.rssi.load(Relaxed),
                    if s.online.load(Relaxed) { "online" } else { "offline" },
                )
            }
        };
        let pattern = self.check > now;
        if self.previous != status || self.pattern != pattern {
            draw(bus, &status, pattern)?;
            self.previous = status;
            self.pattern = pattern;
        }
        Ok(())
    }
}

impl Device {
    /// Whether there are paired relays to ask over LoRa and the radio may.
    fn can_ask_radio(&self, now: u64) -> bool {
        self.with(|r| r.radio_enabled() && !r.radio_links().is_empty() && !r.radio_pairing_open(now))
    }

    /// What a remote relay shows whoever came with the Service Wi-Fi.
    fn visit_screen(&self) -> Option<String> {
        /// How long "done" stays: as long as the relay stays connected after the last download. After a restart into
        /// a new image it is not connected any more, and shows it for the same time.
        const DONE_S: u64 = 60;
        let s = &self.status;
        let (remote, restarting) = self.with(|r| (r.via_bridge(), r.relay_image_restarting()));
        if !remote {
            return None;
        }
        let done_at = u64::from(s.visit_done_at.load(Relaxed));
        if s.pending.load(Relaxed) {
            return Some(format!("NEW FIRMWARE\n{VERSION}\n\nChecking it.\nPlease wait"));
        }
        if s.visiting.load(Relaxed) {
            let progress = s.progress.load(Relaxed);
            let (what, percent) = (progress / 1000 * 1000, progress % 1000);
            if restarting {
                return Some("SERVICE WI-FI\n\nRestarting into the\nnew firmware.\nPlease wait".into());
            }
            if what > 0 {
                let what = if what == RELAY_FIRMWARE { "Relay" } else { "Display" };
                return Some(format!("SERVICE WI-FI\n\n{what} firmware\n{percent} %\n\nPlease wait"));
            }
            if done_at == 0 && s.download_failed.load(Relaxed) {
                return Some(
                    "SERVICE WI-FI\nconnected, but\n\nPolitburo does not\nanswer over it.\nTrying again".into(),
                );
            }
            if done_at == 0 {
                return Some("SERVICE WI-FI\nconnected\n\nAsking Politburo\nfor the firmware.\nPlease wait".into());
            }
        }
        (done_at > 0 && (s.visiting.load(Relaxed) || seconds() < done_at + DONE_S))
            .then(|| format!("DONE\n\nYou can leave.\n\nHopaganda {VERSION}\n{}", &self.id[6..]))
    }
}

fn draw(bus: &mut I2cDriver<'_>, text: &str, checker: bool) -> BusResult {
    let mut chars = text.chars().peekable();
    for row in 0..8 {
        let mut line = [0; 129];
        line[0] = 0x40;
        if checker {
            for (i, pixel) in line[1..].iter_mut().enumerate() {
                if (i / 8 + row) % 2 == 1 {
                    *pixel = 255;
                }
            }
        } else {
            for x in (1..=123).step_by(6) {
                let Some(ch) = chars.next() else { break };
                if ch == '\n' {
                    break;
                }
                line[x..x + 5].copy_from_slice(&hopaganda_render::bitmap::glyph(ch));
                if x == 121 && chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
        }
        bus.write(OLED, &[0, 0xb0 + row as u8, 2, 0x10], BUS_TIMEOUT)?;
        bus.write(OLED, &line, BUS_TIMEOUT)?;
    }
    Ok(())
}

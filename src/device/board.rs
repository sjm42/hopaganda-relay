// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::hal::gpio::Input;
use sys::EspError;

const EXPANDER: u8 = 0x21;
const OLED: u8 = 0x3d;
const LED: u8 = 1 << 6;
const RESET: u8 = 1 << 5;
const POWER: u8 = 1 << 3;
const UNUSED: u8 = (1 << 1) | (1 << 2) | (1 << 4);

type BusResult = std::result::Result<(), EspError>;

pub(super) struct Board {
    user: PinDriver<'static, Input>,
    bus: Option<I2cDriver<'static>>,
    outputs: u8,
    state: Screen,
}

#[derive(Default)]
struct Screen {
    raw: bool,
    pressed: bool,
    edge: u64,
    began: u64,
    confirm: u64,
    awake: u64,
    identify: u64,
    check: u64,
    preview_until: u64,
    preview: String,
    last: u64,
    sleeping: bool,
    previous: String,
    pattern: bool,
}

impl Board {
    pub fn new(user: PinDriver<'static, Input>, mut bus: Option<I2cDriver<'static>>, s: &Status) -> Self {
        let mut outputs = 0;
        if let Some(i2c) = &mut bus {
            s.oled.store(initialize(i2c, &mut outputs, s).is_ok(), Relaxed);
        }
        Self {
            user,
            bus,
            outputs,
            state: Screen::default(),
        }
    }

    pub fn tick(&mut self, d: &Device, action: Option<Action>) -> bool {
        let now = millis();
        let screen = &mut self.state;
        if screen.button(self.user.is_low(), now, d) {
            return true;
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
        screen.last = now;
        if let Some(bus) = &mut self.bus {
            let s = &d.status;
            let timeout = d.with(|r| {
                if r.preview {
                    screen.preview(r, now);
                }
                r.state.settings.oled_timeout
            });
            let led = if screen.confirm > now {
                now % 400 < 200
            } else if screen.identify > now {
                now % 800 < 400
            } else if s.recovery.load(Relaxed) {
                matches!(now%2000,0..200|400..600)
            } else if !s.connected.load(Relaxed) {
                now % 2000 < 800
            } else {
                screen.preview_until > now + 4500
            };
            if s.expander.load(Relaxed) && led == (self.outputs & LED != 0) {
                self.outputs ^= LED;
                s.expander
                    .store(bus.write(EXPANDER, &[2, self.outputs], 60).is_ok(), Relaxed);
            }
            if s.oled.load(Relaxed) && screen.show(bus, d, now, timeout).is_err() {
                s.oled.store(false, Relaxed);
                if s.recovery.load(Relaxed) {
                    d.print_setup();
                }
            }
        }
        false
    }
}

fn initialize(bus: &mut I2cDriver<'_>, outputs: &mut u8, s: &Status) -> BusResult {
    let mut previous = [0];
    let mut direction = [0];
    bus.write_read(EXPANDER, &[2], &mut previous, 60)?;
    bus.write_read(EXPANDER, &[6], &mut direction, 60)?;
    *outputs = (previous[0] & !(UNUSED | RESET | POWER)) | LED;
    bus.write(EXPANDER, &[2, *outputs], 60)?;
    bus.write(EXPANDER, &[6, direction[0] & !(UNUSED | RESET | POWER | LED)], 60)?;
    s.expander.store(true, Relaxed);
    for (bit, delay) in [(POWER, 40), (RESET, 60)] {
        *outputs |= bit;
        bus.write(EXPANDER, &[2, *outputs], 60)?;
        wait(delay);
    }
    bus.write(
        OLED,
        &[
            0, 0xae, 0xd5, 0x80, 0xa8, 63, 0xd3, 0, 0x40, 0xad, 0x8b, 0xa1, 0xc8, 0xda, 0x12, 0x81, 0x80, 0xd9, 0x22,
            0xdb, 0x35, 0xa4, 0xa6, 0xaf,
        ],
        80,
    )
}

impl Screen {
    fn preview(&mut self, r: &mut Relay<Nvs>, now: u64) {
        self.preview = oled_text(&r.preview_text()).chars().take(254).collect();
        r.preview = false;
        self.preview_until = now + 5000;
        self.awake = now;
    }

    fn button(&mut self, down: bool, now: u64, d: &Device) -> bool {
        if self.raw != down {
            self.raw = down;
            self.edge = now;
        }
        if now - self.edge < 50 || down == self.pressed {
            return false;
        }
        self.pressed = down;
        self.awake = now;
        if down {
            self.began = now;
        } else if self.confirm > now {
            self.confirm = 0;
            return true;
        } else if now - self.began >= 10000 {
            self.confirm = now + 8000;
        } else if now - self.began >= 3000 {
            d.request_ap.store(true, Relaxed);
        } else {
            d.with(|r| self.preview(r, now));
        }
        false
    }

    fn show(&mut self, bus: &mut I2cDriver<'_>, d: &Device, now: u64, timeout: u32) -> BusResult {
        let s = &d.status;
        let recovery = s.recovery.load(Relaxed);
        let sleep = timeout > 0
            && now - self.awake >= u64::from(timeout) * 1000
            && !recovery
            && [self.confirm, self.preview_until, self.identify, self.check]
                .iter()
                .all(|&end| end <= now);
        if sleep != self.sleeping {
            bus.write(OLED, &[0, if sleep { 0xae } else { 0xaf }], 80)?;
            self.sleeping = sleep;
        }
        if sleep {
            return Ok(());
        }
        let suffix = &d.id[6..];
        let status = if self.confirm > now {
            "FACTORY RESET?\nPress USER again\nor wait to cancel".into()
        } else if d.restricted || recovery && self.identify <= now && self.preview_until <= now {
            let heading = if d.restricted {
                "Storage error\nHold USER 10s\nfor reset"
            } else {
                "Setup Wi-Fi"
            };
            match s.ap.get() {
                Some((name, pass)) if recovery => format!("{heading}\n{name}\n{pass}\nhttp://10.42.42.1"),
                _ => heading.into(),
            }
        } else if let Some(code) = d.with(|r| r.enrolling(seconds())) {
            // Keep the screen awake while a display can enroll.
            self.awake = now;
            format!("Enroll a display\nCode {code:06}\n\nPress green on\nthe display\n\nHopaganda-{suffix}")
        } else if self.identify > now {
            format!("Identify\nHopaganda-{suffix}\n{}", d.ip())
        } else if self.preview_until > now {
            self.preview.clone()
        } else {
            let count = d.with(|r| r.display_count());
            format!(
                "Hopaganda {VERSION}\n{suffix}\n{}\n{} dBm\nMQTT {}\n{count} display{}{}",
                d.ip(),
                s.rssi.load(Relaxed),
                if s.online.load(Relaxed) { "online" } else { "offline" },
                if count == 1 { "" } else { "s" },
                if s.ble.load(Relaxed) { "" } else { ", no BLE" }
            )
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
                line[x..x + 5].copy_from_slice(&font::glyph(ch));
                if x == 121 && chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
        }
        bus.write(OLED, &[0, 0xb0 + row as u8, 2, 0x10], 80)?;
        bus.write(OLED, &line, 80)?;
    }
    Ok(())
}

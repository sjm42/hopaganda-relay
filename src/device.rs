//! Synchronous ABI used only by main/relay.h. Inputs live for the duration of
//! each call. C allocates the specified output buffers. Never retain their addresses.
use super::*;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Mutex;

static RELAY: Mutex<Option<Relay<Nvs>>> = Mutex::new(None);
struct Nvs;

unsafe extern "C" {
    fn relay_save(bytes: *const u8, len: usize) -> bool;
    fn relay_digest(bytes: *const u8, len: usize, out: *mut u8) -> bool;
    fn relay_reply(req: *mut c_void, status: i32, data: *const u8, len: usize) -> i32;
    fn relay_action(action: i32, url: *const c_char) -> bool;
}

impl Store for Nvs {
    fn replace(&mut self, bytes: &[u8]) -> Result<()> {
        if unsafe { relay_save(bytes.as_ptr(), bytes.len()) } {
            Ok(())
        } else {
            Err(Error::Storage)
        }
    }
    fn digest(&self, bytes: &[u8]) -> Result<[u8; 32]> {
        let mut out = [0; 32];
        if unsafe { relay_digest(bytes.as_ptr(), bytes.len(), out.as_mut_ptr()) } {
            Ok(out)
        } else {
            Err(Error::Storage)
        }
    }
}

fn with_relay<T>(f: impl FnOnce(&mut Relay<Nvs>) -> T) -> Option<T> {
    let mut guard = RELAY.lock().ok()?;
    Some(f(guard.as_mut()?))
}

unsafe fn string<'a>(ptr: *const c_char) -> &'a str {
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap_or_default()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn hg_open(id: *const [u8; 6], bytes: *const u8, len: usize) -> bool {
    let record = (len > 0).then(|| unsafe { std::slice::from_raw_parts(bytes, len) });
    let Ok(mut guard) = RELAY.lock() else { return false };
    *guard = Relay::open(DeviceId(unsafe { *id }), Nvs, record).ok();
    guard.is_some()
}

#[repr(C)]
struct Profile {
    ssid: [u8; 33],
    password: [u8; 128],
    username: [u8; 128],
    identity: [u8; 128],
    domain: [u8; 128],
    ca: [u8; 8193],
    address: [u8; 16],
    mask: [u8; 16],
    gateway: [u8; 16],
    dns: [u8; 16],
}
#[repr(C)]
struct SettingsBuffer {
    profiles: [Profile; 3],
    hostname: [u8; 32],
    ntp: [u8; 128],
    uri: [u8; 256],
    root: [u8; 97],
    username: [u8; 128],
    password: [u8; 256],
    ca: [u8; 8193],
}

fn copy(out: &mut [u8], s: &str) {
    out.fill(0);
    if s.len() < out.len() {
        out[..s.len()].copy_from_slice(s.as_bytes());
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn hg_config(out: *mut SettingsBuffer) {
    let out = unsafe { &mut *out };
    with_relay(|relay| {
        let settings = &relay.state.settings;
        copy(&mut out.hostname, &settings.hostname);
        copy(&mut out.ntp, &settings.ntp);
        let b = &settings.mqtt;
        copy(&mut out.uri, &b.uri);
        copy(&mut out.root, &b.root);
        copy(&mut out.username, &b.username);
        copy(&mut out.password, &b.password);
        copy(&mut out.ca, &b.ca);
        for (slot, p) in out.profiles.iter_mut().zip(&settings.profiles) {
            copy(&mut slot.ssid, &p.ssid);
            copy(&mut slot.password, &p.password);
            copy(&mut slot.username, &p.username);
            copy(&mut slot.identity, &p.identity);
            copy(&mut slot.domain, &p.server_domain);
            copy(&mut slot.ca, &p.ca);
            copy(&mut slot.address, &p.address);
            copy(&mut slot.mask, &p.mask);
            copy(&mut slot.gateway, &p.gateway);
            copy(&mut slot.dns, &p.dns);
        }
    });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn hg_http(
    req: *mut c_void,
    method: *const c_char,
    path: *const c_char,
    token: *const c_char,
    ap: bool,
    body: *const u8,
    len: usize,
    uptime: u64,
    utc: u64,
    system: *const c_char,
) -> i32 {
    let request = unsafe {
        Request {
            method: string(method),
            path: string(path),
            token: string(token),
            maintenance_ap: ap,
            body: std::slice::from_raw_parts(body, len),
            uptime,
            utc: (utc > 0).then_some(utc),
            metrics: serde_json::from_str(string(system)).unwrap_or_default(),
        }
    };
    let unavailable = || Response {
        status: 503,
        body: br#"{"error":"unavailable"}"#.to_vec(),
        action: Action::None,
    };
    // Drop the lock before scheduling actions or blocking on the socket.
    let mut response = with_relay(|r| r.handle(request)).unwrap_or_else(unavailable);
    let code = match &response.action {
        Action::None => 0,
        Action::Identify => 1,
        Action::SelfTest => 2,
        Action::Restart => 3,
        Action::Broker => 4,
        Action::Ota(_) => 5,
    };
    if code != 0 {
        let url = if let Action::Ota(url) = &response.action {
            CString::new(url.as_str()).ok()
        } else {
            None
        };
        if !unsafe { relay_action(code, url.as_ref().map_or(std::ptr::null(), |v| v.as_ptr())) } {
            response = unavailable();
        }
    }
    unsafe { relay_reply(req, response.status.into(), response.body.as_ptr(), response.body.len()) }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn hg_message(
    topic: *const c_char,
    data: *const u8,
    len: usize,
    retained: bool,
    uptime: u64,
    utc: u64,
) -> bool {
    let (topic, payload) = unsafe { (string(topic), std::slice::from_raw_parts(data, len)) };
    with_relay(|r| {
        if r.mqtt(topic, payload, retained, uptime, (utc > 0).then_some(utc))
            .is_err()
        {
            r.event(uptime, "MQTT input rejected");
            false
        } else {
            true
        }
    })
    .unwrap_or(false)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn hg_report(out: *mut u8, force: bool) -> i32 {
    with_relay(|r| {
        if !force && !r.report_pending {
            return 0;
        }
        let Ok(bytes) = r.acceptance() else { return 0 };
        // Six relay bytes, seven target bytes and at most ten revision bytes fit in 32.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len()) };
        r.report_pending = false;
        bytes.len() as i32
    })
    .unwrap_or(0)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn hg_display(text: *mut u8, force: bool) -> u32 {
    with_relay(|r| {
        if force || r.preview {
            let buffer = unsafe { std::slice::from_raw_parts_mut(text, 256) };
            let plain = oled_text(&r.preview_text());
            let mut cursor = 0;
            for c in plain.chars().take(254) {
                buffer[cursor] = match c {
                    '\n' | ' '..='~' => c as u8,
                    'Å' | 'å' => 0x80,
                    _ => b'?',
                };
                cursor += 1;
            }
            buffer[cursor] = 0;
            r.preview = false;
        }
        r.state.settings.oled_timeout
    })
    .unwrap_or(120)
}

#[unsafe(no_mangle)]
unsafe extern "C" fn hg_version_ok(current: *const c_char, candidate: *const c_char) -> bool {
    unsafe { ota_allowed(string(current), string(candidate)) }
}

// Called on the board task only. The log stores state transitions, never payloads.
#[unsafe(no_mangle)]
extern "C" fn hg_health(seconds: u64, flags: u8) {
    use std::sync::atomic::{AtomicU8, Ordering};
    static LAST: AtomicU8 = AtomicU8::new(0);
    let changed = LAST.swap(flags, Ordering::Relaxed) ^ flags;
    if changed == 0 {
        return;
    }
    with_relay(|r| {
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
            let mask = 1 << index;
            if changed & mask != 0 {
                r.event(seconds, if flags & mask != 0 { up } else { down });
            }
        }
    });
}

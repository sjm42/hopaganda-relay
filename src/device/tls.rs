// SPDX-License-Identifier: MIT
//! Server certificate pinning for HTTPS clients ([`attach`] and [`Handshake`]; the relay OTA uses them), and the
//! development TLS probe for the managed-mode trial: HTTPS requests through esp-tls and mbedTLS with the server
//! certificate captured or pinned. Each probe request logs the negotiated version, cipher suite, certificate
//! fingerprint, timings and memory.
use super::*;
use crate::TlsProbe;
use sha2::{Digest, Sha256};
use std::{
    cell::UnsafeCell,
    ffi::{CStr, c_int, c_void},
    time::Instant,
};

/// One probe at a time.
static BUSY: AtomicBool = AtomicBool::new(false);
/// The verification callback has no per-connection argument: one handshake through [`attach`] at a time.
static HANDSHAKE: Mutex<()> = Mutex::new(());
static VERIFY: Mutex<Verify> = Mutex::new(Verify {
    pin: None,
    seen: None,
    flags: 0,
});

struct Verify {
    pin: Option<[u8; 32]>,
    /// SHA-256 of the leaf certificate's DER, as presented in the last handshake.
    seen: Option<[u8; 32]>,
    /// mbedTLS verification flags for the leaf before the pin decision.
    flags: u32,
}

/// An empty trust chain, so that mbedTLS calls the verification callback instead of refusing a missing CA chain.
/// esp_crt_bundle does the same. mbedTLS only reads it.
struct Dummy(UnsafeCell<sys::mbedtls_x509_crt>);
unsafe impl Sync for Dummy {}
static DUMMY: Dummy = Dummy(UnsafeCell::new(unsafe { core::mem::zeroed() }));

const NOT_TRUSTED: u32 = sys::MBEDTLS_X509_BADCERT_NOT_TRUSTED;

/// Held from setting the pin until a connection set up with [`attach`] has finished its handshake.
pub(super) struct Handshake(#[expect(dead_code, reason = "held, not read")] std::sync::MutexGuard<'static, ()>);

impl Handshake {
    /// Wait for any other handshake, then require `pin` for the next one, or capture the certificate without one.
    pub(super) fn begin(pin: Option<[u8; 32]>) -> Self {
        let guard = HANDSHAKE.lock().unwrap_or_else(|e| e.into_inner());
        *VERIFY.lock().unwrap_or_else(|e| e.into_inner()) = Verify {
            pin,
            seen: None,
            flags: 0,
        };
        Handshake(guard)
    }

    /// The leaf certificate's SHA-256 and its mbedTLS flags before the pin decision, once the handshake has run.
    pub(super) fn seen(&self) -> (Option<[u8; 32]>, u32) {
        VERIFY.lock().map(|v| (v.seen, v.flags)).unwrap_or((None, 0))
    }
}

/// esp-tls calls this with the connection's `mbedtls_ssl_config` in place of a certificate bundle.
pub(super) unsafe extern "C" fn attach(conf: *mut c_void) -> sys::esp_err_t {
    let conf = conf.cast::<sys::mbedtls_ssl_config>();
    unsafe {
        sys::mbedtls_ssl_conf_verify(conf, Some(verify), core::ptr::null_mut());
        sys::mbedtls_ssl_conf_ca_chain(conf, DUMMY.0.get(), core::ptr::null_mut());
    }
    sys::ESP_OK
}

/// Called for each certificate of the presented chain, the leaf (depth 0) last. Only the leaf decides: with a pin
/// it must match, without one it is captured (trust on first use). Hostname, validity dates and the handshake's
/// proof of key possession are still checked by mbedTLS: only the missing-trust flag is cleared.
unsafe extern "C" fn verify(_: *mut c_void, crt: *mut sys::mbedtls_x509_crt, depth: c_int, flags: *mut u32) -> c_int {
    if crt.is_null() || flags.is_null() {
        return sys::MBEDTLS_ERR_X509_FATAL_ERROR;
    }
    let (crt, flags) = unsafe { (&*crt, &mut *flags) };
    if depth > 0 {
        *flags &= !NOT_TRUSTED;
        return 0;
    }
    let Ok(mut v) = VERIFY.lock() else {
        return sys::MBEDTLS_ERR_X509_FATAL_ERROR;
    };
    if crt.raw.p.is_null() {
        return sys::MBEDTLS_ERR_X509_FATAL_ERROR;
    }
    let der = unsafe { std::slice::from_raw_parts(crt.raw.p, crt.raw.len) };
    let digest: [u8; 32] = Sha256::digest(der).into();
    v.seen = Some(digest);
    v.flags = *flags;
    if v.pin.is_none_or(|pin| pin == digest) {
        *flags &= !NOT_TRUSTED;
    }
    0
}

#[derive(Clone, Copy)]
struct Memory {
    internal: usize,
    internal_min: usize,
    largest: usize,
    psram: usize,
}

impl Memory {
    fn now() -> Self {
        unsafe {
            Memory {
                internal: sys::heap_caps_get_free_size(sys::MALLOC_CAP_INTERNAL),
                internal_min: sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_INTERNAL),
                largest: sys::heap_caps_get_largest_free_block(sys::MALLOC_CAP_INTERNAL),
                psram: sys::heap_caps_get_free_size(sys::MALLOC_CAP_SPIRAM),
            }
        }
    }
}

/// Frees the esp-tls connection however the request ends.
struct Connection(*mut sys::esp_tls_t);

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe { sys::esp_tls_conn_destroy(self.0) };
    }
}

const STACK: usize = 16384;

pub(super) fn start(d: Arc<Device>, probe: TlsProbe) -> bool {
    if BUSY.swap(true, Relaxed) {
        return false;
    }
    // The probe never writes flash, so its stack can live in PSRAM.
    let spawned = spawn_task(c"tls-probe", STACK, StackIn::Psram, move || {
        run(&d, &probe);
        BUSY.store(false, Relaxed);
    });
    if spawned.is_err() {
        BUSY.store(false, Relaxed);
        return false;
    }
    true
}

fn run(d: &Device, p: &TlsProbe) {
    let target = format!("https://{}:{}{}", p.host, p.port, p.path);
    let base = Memory::now();
    let (mut ok, mut failed, mut worst) = (0u32, 0u32, base);
    let mut last = json!(null);
    for i in 1..=p.count {
        if utc().is_none() {
            println!("TLS probe: waiting for time before {target}");
            *d.status.tls_probe.lock().unwrap_or_else(|e| e.into_inner()) = json!({"target":target,"state":"no time"});
            return;
        }
        let outcome = once(p);
        let now = Memory::now();
        worst.internal = worst.internal.min(now.internal);
        worst.largest = worst.largest.min(now.largest);
        worst.psram = worst.psram.min(now.psram);
        match outcome {
            Ok(r) => {
                ok += 1;
                println!(
                    "TLS probe {i}/{}: {target} {} {} in {} ms, HTTP {}, {} bytes; cert {}; internal {} (peak use \
                     {}), largest {}, PSRAM {}; stack {} unused",
                    p.count,
                    r["version"].as_str().unwrap_or("?"),
                    r["suite"].as_str().unwrap_or("?"),
                    r["handshake_ms"],
                    r["http"],
                    r["bytes"],
                    r["cert_sha256"].as_str().unwrap_or("?"),
                    r["internal_after"],
                    r["internal_peak_use"],
                    r["largest_during"],
                    r["psram_during"],
                    r["stack_unused"],
                );
                last = r;
            }
            Err(e) => {
                failed += 1;
                println!("TLS probe {i}/{}: {target} failed: {e:#}", p.count);
                last = json!({"error":format!("{e:#}")});
            }
        }
        *d.status.tls_probe.lock().unwrap_or_else(|e| e.into_inner()) = json!({
            "target":target,"state":if i == p.count {"done"} else {"running"},"ok":ok,"failed":failed,
            "internal_before":base.internal,"internal_lowest":worst.internal,"internal_min_ever":now.internal_min,
            "largest_lowest":worst.largest,"psram_lowest":worst.psram,"last":last,
        });
        if i < p.count {
            thread::sleep(Duration::from_secs(2));
        }
    }
}

fn once(p: &TlsProbe) -> anyhow::Result<serde_json::Value> {
    let handshake = Handshake::begin(p.pin);
    let before = Memory::now();
    let tls = Connection(unsafe { sys::esp_tls_init() });
    anyhow::ensure!(!tls.0.is_null(), "no memory for the connection");
    let mut cfg: sys::esp_tls_cfg_t = unsafe { core::mem::zeroed() };
    cfg.timeout_ms = 15_000;
    cfg.crt_bundle_attach = Some(attach);
    let started = Instant::now();
    let connected =
        unsafe { sys::esp_tls_conn_new_sync(p.host.as_ptr().cast(), p.host.len() as _, p.port.into(), &cfg, tls.0) };
    let handshake_ms = started.elapsed().as_millis() as u64;
    let during = Memory::now();
    let (seen, flags) = handshake.seen();
    drop(handshake);
    let cert = seen.map(|s| crate::backup::hex(&s));
    if connected != 1 {
        let (mut code, mut tls_flags) = (0, 0);
        let mut handle = core::ptr::null_mut();
        unsafe {
            if sys::esp_tls_get_error_handle(tls.0, &mut handle) == sys::ESP_OK && !handle.is_null() {
                sys::esp_tls_get_and_clear_last_error(handle, &mut code, &mut tls_flags);
            }
        }
        let pinned = match (p.pin, seen) {
            (Some(pin), Some(s)) if pin != s => " (certificate differs from the pin)",
            _ => "",
        };
        anyhow::bail!(
            "handshake failed after {handshake_ms} ms: mbedTLS -0x{:04x}, verify flags 0x{:x}, leaf flags 0x{flags:x}, \
             cert {}{pinned}",
            code.unsigned_abs(),
            tls_flags,
            cert.as_deref().unwrap_or("none"),
        );
    }
    let ssl = unsafe { sys::esp_tls_get_ssl_context(tls.0) }.cast::<sys::mbedtls_ssl_context>();
    anyhow::ensure!(!ssl.is_null(), "no TLS context");
    let text = |s: *const core::ffi::c_char| {
        if s.is_null() {
            "?".to_string()
        } else {
            unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned()
        }
    };
    let version = text(unsafe { sys::mbedtls_ssl_get_version(ssl) });
    let suite = text(unsafe { sys::mbedtls_ssl_get_ciphersuite(ssl) });

    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hopaganda-relay\r\nConnection: close\r\n\r\n",
        p.path, p.host
    );
    let mut sent = 0;
    while sent < request.len() {
        let n = unsafe { sys::esp_tls_conn_write(tls.0, request[sent..].as_ptr().cast(), request.len() - sent) };
        anyhow::ensure!(n > 0, "write failed: {n}");
        sent += n as usize;
    }
    let mut buffer = [0u8; 1024];
    let mut head = Vec::new();
    let mut bytes = 0usize;
    let peak = Memory::now();
    loop {
        let n = unsafe { sys::esp_tls_conn_read(tls.0, buffer.as_mut_ptr().cast(), buffer.len()) };
        if n <= 0 {
            break;
        }
        let n = n as usize;
        if head.len() < 64 {
            head.extend_from_slice(&buffer[..n.min(64 - head.len())]);
        }
        bytes += n;
        if bytes > 256 * 1024 {
            break;
        }
    }
    let http = std::str::from_utf8(&head)
        .ok()
        .and_then(|h| h.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok());
    drop(tls);
    let after = Memory::now();
    let stack_unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
    Ok(json!({
        "version":version,"suite":suite,"cert_sha256":cert,"leaf_flags":flags,"pinned":p.pin.is_some(),
        "handshake_ms":handshake_ms,"http":http,"bytes":bytes,
        "internal_before":before.internal,"internal_after":after.internal,
        "internal_peak_use":before.internal.saturating_sub(during.internal.min(peak.internal)),
        "largest_during":during.largest.min(peak.largest),"psram_during":during.psram.min(peak.psram),
        "psram_peak_use":before.psram.saturating_sub(during.psram.min(peak.psram)),
        "stack_unused":stack_unused,"stack":STACK,
    }))
}

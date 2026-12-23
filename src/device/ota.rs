// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::{
    handle::RawHandle,
    http::client::{Configuration, EspHttpConnection, FollowRedirectsPolicy, Method},
    ota::EspFirmwareInfoLoad,
};
use sha2::{Digest, Sha256};

/// The OTA task's stack, in internal RAM: a task that writes flash cannot have its stack in PSRAM. An update used
/// 3.1 KiB of it over HTTP and 4.4 KiB over HTTPS, handshake included.
const STACK: usize = 12288;

pub(super) fn start(d: Arc<Device>, update: OtaRequest) -> bool {
    if d.status.pending.load(Relaxed) || d.status.ota.swap(1, Relaxed) == 1 {
        return false;
    }
    let task = d.clone();
    if spawn_task(c"ota", STACK, StackIn::Internal, move || {
        println!("OTA: fetching {}", update.url);
        let source = Source {
            url: &update.url,
            pin: update.pin,
            bearer: None,
            expect: None,
        };
        let result = download(&source, &task.status.progress);
        task.status.progress.store(0, Relaxed);
        let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
        match result {
            Ok(_) => {
                println!("OTA: image verified and activated, stack {unused} of {STACK} unused; restarting into it");
                esp_idf_svc::hal::reset::restart()
            }
            Err(e) => eprintln!("OTA: update rejected or interrupted: {e:#}; stack {unused} of {STACK} unused"),
        }
        task.status.ota.store(-1, Relaxed);
    })
    .is_err()
    {
        d.status.ota.store(-1, Relaxed);
        return false;
    }
    true
}

/// Install the relay image Politburo assigns: the same streaming write, from the device listener with the pinned
/// certificate and device token, the size and SHA-256 checked before the slot is set to boot. The relay restarts into
/// it later, when no display is connected.
pub(super) fn start_central(d: Arc<Device>, fetch: crate::ImageFetch) -> bool {
    if d.status.pending.load(Relaxed) || d.status.ota.swap(1, Relaxed) == 1 {
        return false;
    }
    let task = d.clone();
    let spawned = spawn_task(c"ota", STACK, StackIn::Internal, move || {
        let hex: String = fetch.sha256.iter().map(|b| format!("{b:02x}")).collect();
        let url = format!("https://{}:{}/device/v1/firmware/{hex}", fetch.to.host, fetch.to.port);
        let bearer = format!("Bearer {}", fetch.to.token);
        println!("OTA: fetching relay image {} from Politburo", &hex[..8]);
        let source = Source {
            url: &url,
            pin: Some(fetch.to.pin),
            bearer: Some(&bearer),
            expect: Some((fetch.sha256, fetch.bytes)),
        };
        let result = download(&source, &task.status.progress);
        task.status.progress.store(0, Relaxed);
        let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
        match result {
            Ok(slot) => {
                task.status.download_failed.store(false, Relaxed);
                let stored = task.with(|r| r.relay_image_written(fetch.sha256, &slot, seconds()));
                println!(
                    "OTA: relay image {} verified and written to {slot}{}; stack {unused} of {STACK} unused; \
                         restarting into it when no display is connected",
                    &hex[..8],
                    if stored.is_ok() {
                        ""
                    } else {
                        ", but the record was not stored"
                    }
                );
                task.status.ota.store(0, Relaxed);
            }
            Err(e) if e.downcast_ref::<Refused>().is_some() => {
                let _ = task.with(|r| r.relay_image_invalid(fetch.sha256, seconds()));
                eprintln!("OTA: relay image {} refused: {e:#}; not fetched again", &hex[..8]);
                task.status.ota.store(-1, Relaxed);
            }
            Err(e) => {
                let wait = task.with(|r| r.relay_image_failed(seconds()));
                task.status.download_failed.store(true, Relaxed);
                eprintln!(
                    "OTA: relay image {} not fetched: {e:#}; trying again in {wait} s",
                    &hex[..8]
                );
                task.status.ota.store(-1, Relaxed);
            }
        }
    });
    if spawned.is_err() {
        d.status.ota.store(-1, Relaxed);
        return false;
    }
    true
}

/// Flash block erased in one operation when a write covers it whole and aligned.
const ERASE_BLOCK: usize = 64 * 1024;

/// Where an image comes from and what it must be.
struct Source<'a> {
    url: &'a str,
    pin: Option<[u8; 32]>,
    /// The `Authorization` header value.
    bearer: Option<&'a str>,
    /// SHA-256 and size Politburo named. Any version of this project may then be installed, older ones too.
    expect: Option<([u8; 32], u32)>,
}

/// The file is not the image asked for: it is not fetched again.
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Stream the image into the inactive slot and set it to boot. Returns the slot's label.
fn download(update: &Source<'_>, progress: &AtomicU32) -> anyhow::Result<String> {
    let expect = update.expect;
    let https = update.url.starts_with("https://");
    // Certificate dates need the clock.
    anyhow::ensure!(!https || utc().is_some(), "Waiting for the time before an HTTPS update");
    let mut http = EspHttpConnection::new(&Configuration {
        timeout: Some(Duration::from_secs(10)),
        follow_redirects_policy: FollowRedirectsPolicy::FollowNone,
        crt_bundle_attach: match (https, update.pin) {
            (false, _) => None,
            (true, Some(_)) => Some(tls::attach),
            (true, None) => Some(sys::esp_crt_bundle_attach),
        },
        ..Default::default()
    })?;
    // The handshake runs inside initiate_request.
    let handshake = update.pin.map(|pin| tls::Handshake::begin(Some(pin)));
    let mut headers = vec![("User-Agent", "hopaganda-relay")];
    if let Some(bearer) = update.bearer {
        headers.push(("Authorization", bearer));
    }
    let requested = http.initiate_request(Method::Get, update.url, &headers);
    if let Some(handshake) = handshake {
        let (seen, flags) = handshake.seen();
        drop(handshake);
        let Some(seen) = seen else {
            // No certificate came: the connection failed before it, or the server sent none.
            requested?;
            anyhow::bail!("no server certificate");
        };
        let cert = crate::backup::hex(&seen);
        anyhow::ensure!(
            Some(seen) == update.pin,
            "server certificate {cert} is not the pinned one"
        );
        // Flags other than the missing trust (cleared by the pin) fail the handshake: name or dates.
        requested.map_err(|e| anyhow::anyhow!("{e}; pinned certificate {cert}, flags 0x{flags:x}"))?;
        println!("OTA: server certificate matches the pin");
    } else {
        requested?;
    }
    http.initiate_response()?;
    anyhow::ensure!(http.status() == 200, "Update unavailable: status {}", http.status());
    let length = http.header("Content-Length").map(str::parse::<usize>).transpose()?;
    if let Some((_, bytes)) = update.expect
        && length.is_some_and(|l| l != bytes as usize)
    {
        return Err(Refused(format!("Politburo sends {length:?} bytes, not {bytes}")).into());
    }
    let mut sha = Sha256::new();
    #[repr(align(4))]
    struct Buffer([u8; 4096]);
    let mut buffer = Box::new(Buffer([0; 4096]));
    let mut used = 0;
    let mut file_size = 0;
    loop {
        let count = http.read(&mut buffer.0[used..])?;
        anyhow::ensure!(count > 0, "Missing descriptor");
        used += count;
        if let Some(info) = EspFirmwareInfoLoad.fetch_native(&buffer.0[..used]) {
            let name = info.app_desc.project_name;
            let version = info.app_desc.version;
            let name = std::ffi::CStr::from_bytes_until_nul(&name)?.to_str()?;
            let version = std::ffi::CStr::from_bytes_until_nul(&version)?.to_str()?;
            let compatible =
                name == env!("CARGO_PKG_NAME") && (update.expect.is_some() || ota_allowed(VERSION, version));
            if !compatible {
                let text = format!(
                    "Incompatible firmware: {name} {version} cannot replace {} {VERSION}",
                    env!("CARGO_PKG_NAME")
                );
                return Err(Refused(text).into());
            }
            println!("OTA: {name} {VERSION} -> {version}");
            break;
        }
    }
    println!(
        "OTA: {} bytes announced, image accepted",
        length.map_or("unknown".into(), |l| l.to_string())
    );
    let began = millis();
    let (mut writing, mut reported) = (0, 0);
    let mut ota = EspOta::new()?;
    let slot = ota.get_update_slot()?.label.to_string();
    // Erase as the image arrives: erasing the whole 6 MiB slot up front stalls the download for over a minute. ESP-IDF
    // erases exactly the sectors each write covers, so writes of whole aligned 64 KiB blocks get fast block erases
    // instead of sixteen sector erases each. The staging buffer lives in PSRAM.
    let mut update = ota.initiate_update_with_known_size(sys::OTA_WITH_SEQUENTIAL_WRITES as usize)?;
    let mut staged = Vec::new();
    staged.try_reserve_exact(ERASE_BLOCK + buffer.0.len())?;
    staged.extend_from_slice(&buffer.0[..used]);
    sha.update(&buffer.0[..used]);
    loop {
        let count = http.read(&mut buffer.0).map_err(|e| {
            anyhow::anyhow!(
                "read after {} bytes, {} ms: {e}",
                file_size + staged.len(),
                millis() - began
            )
        })?;
        staged.extend_from_slice(&buffer.0[..count]);
        sha.update(&buffer.0[..count]);
        while staged.len() >= ERASE_BLOCK || count == 0 && !staged.is_empty() {
            let block = staged.len().min(ERASE_BLOCK);
            let write = millis();
            update.write(&staged[..block])?;
            writing += millis() - write;
            file_size += block;
            staged.drain(..block);
            if let Some(length) = length.filter(|l| *l > 0) {
                progress.store(RELAY_FIRMWARE + (file_size * 100 / length).min(100) as u32, Relaxed);
            }
        }
        if file_size - reported >= 256 * 1024 {
            reported = file_size;
            let internal = unsafe { sys::heap_caps_get_minimum_free_size(sys::MALLOC_CAP_INTERNAL) };
            println!(
                "OTA: {file_size} bytes in {} ms, {writing} ms writing flash, internal RAM low {internal}",
                millis() - began
            );
        }
        if count == 0 {
            break;
        }
    }
    println!(
        "OTA: {file_size} bytes in {} ms, {writing} ms writing flash",
        millis() - began
    );
    anyhow::ensure!(
        length.is_none_or(|len| len == file_size)
            && unsafe { sys::esp_http_client_is_complete_data_received(http.handle()) },
        "Truncated image"
    );
    if let Some((digest, bytes)) = expect {
        let got: [u8; 32] = sha.finalize().into();
        if file_size != bytes as usize || got != digest {
            update.abort()?;
            return Err(Refused(format!("got {file_size} bytes that are not the image Politburo named")).into());
        }
    }
    update.finish()?.activate()?;
    Ok(slot)
}

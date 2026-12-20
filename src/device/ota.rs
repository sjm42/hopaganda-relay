// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::{
    handle::RawHandle,
    http::client::{Configuration, EspHttpConnection, FollowRedirectsPolicy, Method},
    ota::EspFirmwareInfoLoad,
};

/// The OTA thread's stack, in internal RAM: a task that writes flash cannot have its stack in PSRAM. An update used
/// 3.1 KiB of it over HTTP and 4.4 KiB over HTTPS, handshake included.
const STACK: usize = 12288;

pub(super) fn start(d: Arc<Device>, update: OtaRequest) -> bool {
    if d.status.pending.load(Relaxed) || d.status.ota.swap(1, Relaxed) == 1 {
        return false;
    }
    let task = d.clone();
    if thread::Builder::new()
        .name("ota".into())
        .stack_size(STACK)
        .spawn(move || {
            println!("OTA: fetching {}", update.url);
            let result = download(&update);
            let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
            match result {
                Ok(()) => {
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

/// Flash block erased in one operation when a write covers it whole and aligned.
const ERASE_BLOCK: usize = 64 * 1024;

fn download(update: &OtaRequest) -> anyhow::Result<()> {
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
    let requested = http.initiate_request(Method::Get, &update.url, &[]);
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
    anyhow::ensure!(http.status() == 200, "Update unavailable");
    let length = http.header("Content-Length").map(str::parse::<usize>).transpose()?;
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
            anyhow::ensure!(
                name == env!("CARGO_PKG_NAME") && ota_allowed(VERSION, version),
                "Incompatible firmware: {name} {version} cannot replace {} {VERSION}",
                env!("CARGO_PKG_NAME")
            );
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
    // Erase as the image arrives: erasing the whole 6 MiB slot up front stalls the download for over a minute. ESP-IDF
    // erases exactly the sectors each write covers, so writes of whole aligned 64 KiB blocks get fast block erases
    // instead of sixteen sector erases each. The staging buffer lives in PSRAM.
    let mut update = ota.initiate_update_with_known_size(sys::OTA_WITH_SEQUENTIAL_WRITES as usize)?;
    let mut staged = Vec::new();
    staged.try_reserve_exact(ERASE_BLOCK + buffer.0.len())?;
    staged.extend_from_slice(&buffer.0[..used]);
    loop {
        let count = http.read(&mut buffer.0).map_err(|e| {
            anyhow::anyhow!(
                "read after {} bytes, {} ms: {e}",
                file_size + staged.len(),
                millis() - began
            )
        })?;
        staged.extend_from_slice(&buffer.0[..count]);
        while staged.len() >= ERASE_BLOCK || count == 0 && !staged.is_empty() {
            let block = staged.len().min(ERASE_BLOCK);
            let write = millis();
            update.write(&staged[..block])?;
            writing += millis() - write;
            file_size += block;
            staged.drain(..block);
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
    update.finish()?.activate()?;
    Ok(())
}

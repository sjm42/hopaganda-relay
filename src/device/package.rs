// SPDX-License-Identifier: MIT
//! Display firmware packages: fetched over HTTP into RAM (PSRAM, by the allocator's size rule) for displays to pull
//! over BLE. Nothing is written to flash, so a restart fetches again.
use super::*;
use esp_idf_svc::http::client::{Configuration, EspHttpConnection, FollowRedirectsPolicy, Method};
use hopaganda_proto::firmware::MAX_PACKAGE_BYTES;
use sha2::{Digest, Sha256};

/// Wait this long after a failed fetch before trying the same URL again.
pub(super) const RETRY_S: u64 = 600;
/// The fetch thread's stack, in PSRAM. A fetch over HTTP used about 2.7 KiB; HTTPS adds a few KiB for the handshake.
const STACK: usize = 16384;

/// Fetch `url` on its own thread and hand the package to the relay. Returns false if a fetch is already running.
pub(super) fn start(d: Arc<Device>, url: String) -> bool {
    if d.fetching_package.swap(true, Relaxed) {
        return false;
    }
    let task = d.clone();
    // A PSRAM stack: the fetch writes no flash, and the relay methods it calls are RAM-only.
    let spawned = spawn_with_psram_stack(c"package", STACK, move || {
        println!("Display firmware: fetching {url}");
        let began = millis();
        // The relay records a refused package itself; a failed download is recorded here.
        let result = match download(&url) {
            Ok(bytes) => {
                let digest: [u8; 32] = Sha256::digest(&bytes).into();
                task.with(|r| r.install_display_firmware(url.clone(), bytes, digest, seconds()))
            }
            Err(e) => {
                let message = format!("{e:#}");
                task.with(|r| r.display_firmware_failed(message.clone(), seconds()));
                Err(message)
            }
        };
        let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
        match result {
            Ok(text) => println!(
                "Display firmware: holding {text} in {:.1} s, stack {unused} of {STACK} unused",
                (millis() - began) as f32 / 1000.0
            ),
            Err(message) => {
                eprintln!("Display firmware: {message}; trying again in {} min", RETRY_S / 60);
                task.package_retry_at.store((seconds() + RETRY_S) as u32, Relaxed);
            }
        }
        task.fetching_package.store(false, Relaxed);
    });
    if spawned.is_err() {
        d.fetching_package.store(false, Relaxed);
        return false;
    }
    true
}

fn download(url: &str) -> anyhow::Result<Vec<u8>> {
    let mut http = EspHttpConnection::new(&Configuration {
        timeout: Some(Duration::from_secs(10)),
        follow_redirects_policy: FollowRedirectsPolicy::FollowNone,
        ..Default::default()
    })?;
    http.initiate_request(Method::Get, url, &[])?;
    http.initiate_response()?;
    anyhow::ensure!(http.status() == 200, "HTTP status {}", http.status());
    let length = http.header("Content-Length").map(str::parse::<usize>).transpose()?;
    let limit = MAX_PACKAGE_BYTES as usize;
    anyhow::ensure!(length.is_none_or(|l| l <= limit), "larger than {limit} bytes");
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length.unwrap_or(2 * 1024 * 1024))?;
    let mut buffer = vec![0u8; 4096];
    loop {
        let count = http.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        anyhow::ensure!(bytes.len() + count <= limit, "larger than {limit} bytes");
        bytes.try_reserve(count)?;
        bytes.extend_from_slice(&buffer[..count]);
    }
    anyhow::ensure!(
        length.is_none_or(|l| l == bytes.len()),
        "truncated at {} bytes",
        bytes.len()
    );
    Ok(bytes)
}

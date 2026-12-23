// SPDX-License-Identifier: MIT
//! Display firmware packages: fetched over HTTP from the local URL, or from Politburo's device listener by digest
//! while managed, into RAM (PSRAM, by the allocator's size rule) for displays to pull over BLE. Nothing is written to
//! flash, so a restart fetches again.
use super::*;
use esp_idf_svc::http::client::{Configuration, EspHttpConnection, FollowRedirectsPolicy, Method};
use hopaganda_proto::firmware::MAX_PACKAGE_BYTES;
use sha2::{Digest, Sha256};

/// Wait this long after a failed fetch before trying the same URL again.
pub(super) const RETRY_S: u64 = 600;
/// The fetch thread's stack, in PSRAM. A fetch over HTTP used about 2.7 KiB; HTTPS adds a few KiB for the handshake.
const STACK: usize = 16384;

/// Fetch the package on its own thread and hand it to the relay. Returns false if a fetch is already running.
pub(super) fn start(d: Arc<Device>, source: PackageSource) -> bool {
    if d.fetching_package.swap(true, Relaxed) {
        return false;
    }
    let task = d.clone();
    // A PSRAM stack: the fetch writes no flash, and the relay methods it calls are RAM-only.
    let spawned = spawn_task(c"package", STACK, StackIn::Psram, move || {
        let url = source.label();
        println!("Display firmware: fetching {url}");
        let began = millis();
        let downloaded = match &source {
            PackageSource::Url(url) => download(url),
            PackageSource::Politburo { to, sha256, bytes } => download_central(to, sha256, *bytes),
        };
        // The relay records a refused package itself; a failed download is recorded here.
        let result = match downloaded {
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

/// `GET /device/v1/firmware/{sha256}` with the pinned certificate and the device token. The relay checks the size and
/// digest against the settings when it takes the package.
fn download_central(to: &crate::upload::Listener, sha256: &[u8; 32], bytes: u32) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        u64::from(bytes) <= MAX_PACKAGE_BYTES as u64,
        "larger than {MAX_PACKAGE_BYTES} bytes"
    );
    let mut http = EspHttpConnection::new(&Configuration {
        timeout: Some(Duration::from_secs(15)),
        follow_redirects_policy: FollowRedirectsPolicy::FollowNone,
        crt_bundle_attach: Some(tls::attach),
        ..Default::default()
    })?;
    let hex: String = sha256.iter().map(|b| format!("{b:02x}")).collect();
    let url = format!("https://{}:{}/device/v1/firmware/{hex}", to.host, to.port);
    let auth = format!("Bearer {}", to.token);
    let headers = [("Authorization", auth.as_str()), ("User-Agent", "hopaganda-relay")];
    let handshake = tls::Handshake::begin(Some(to.pin));
    let requested = http.initiate_request(Method::Get, &url, &headers);
    let (seen, _) = handshake.seen();
    drop(handshake);
    requested?;
    anyhow::ensure!(seen == Some(to.pin), "Politburo's certificate is not the pinned one");
    http.initiate_response()?;
    anyhow::ensure!(http.status() == 200, "Politburo answered {}", http.status());
    let length = http.header("Content-Length").map(str::parse::<usize>).transpose()?;
    let expected = bytes as usize;
    anyhow::ensure!(
        length.is_none_or(|l| l == expected),
        "Politburo sends {length:?} bytes, not {expected}"
    );
    read_all(&mut http, expected)
}

/// Read the whole answer, at most `limit` bytes.
fn read_all(http: &mut EspHttpConnection, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(limit)?;
    let mut buffer = vec![0u8; 4096];
    loop {
        let count = http.read(&mut buffer)?;
        if count == 0 {
            return Ok(bytes);
        }
        anyhow::ensure!(bytes.len() + count <= limit, "larger than {limit} bytes");
        bytes.extend_from_slice(&buffer[..count]);
    }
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

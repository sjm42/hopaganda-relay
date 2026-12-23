// SPDX-License-Identifier: MIT
//! Display firmware packages: fetched over HTTP from the local URL, or from Politburo's device listener by digest
//! while managed. A fetched package is checked in PSRAM, then written to the `package` partition, where displays pull
//! it from over BLE. It is still there after a restart, so it is offered without the network.
use super::*;
use crate::package::{Kept, PARTITION_BYTES, SECTOR};
use esp_idf_svc::{
    handle::RawHandle,
    http::client::{Configuration, EspHttpConnection, FollowRedirectsPolicy, Method},
    partition::EspPartition,
};
use hopaganda_proto::firmware::MAX_PACKAGE_BYTES;
use sha2::{Digest, Sha256};

/// Wait this long after a failed fetch before trying the same URL again.
pub(super) const RETRY_S: u64 = 600;
const VISIT_RETRY_S: u64 = 20;
/// The fetch thread's stack, in PSRAM. A fetch over HTTP used about 2.7 KiB; HTTPS adds a few KiB for the handshake.
const STACK: usize = 16384;
/// The stack of the task that writes flash, in internal RAM.
const WRITE_STACK: usize = 4096;
/// Flash block erased in one operation.
const ERASE_BLOCK: usize = 64 * 1024;

/// The `package` partition, mapped into memory for as long as the relay runs. Only [`write`] changes it, after the
/// relay has let go of the package it held.
pub(super) struct Room {
    partition: *const sys::esp_partition_t,
    flash: &'static [u8],
}

// The partition record is constant, and ESP-IDF's flash operations take their own lock.
unsafe impl Send for Room {}
unsafe impl Sync for Room {}

impl Room {
    /// `None` on a relay with the partition table from before 2.0.0, which an update over the network cannot change.
    pub(super) fn open() -> Option<Self> {
        let partition = unsafe { EspPartition::cnew(c"package") }.ok().flatten()?;
        if partition.size() != PARTITION_BYTES {
            return None;
        }
        let (mut start, mut handle) = (std::ptr::null(), 0);
        let mapped = unsafe {
            sys::esp_partition_mmap(
                partition.handle(),
                0,
                PARTITION_BYTES,
                sys::esp_partition_mmap_flag_t_ESP_PARTITION_MMAP_DATA,
                &mut start,
                &mut handle,
            )
        };
        if mapped != sys::ESP_OK {
            eprintln!("Display firmware: cannot map its flash partition ({mapped:#x})");
            return None;
        }
        Some(Self {
            partition: partition.handle(),
            // SAFETY: mapped above with this length, and never unmapped.
            flash: unsafe { std::slice::from_raw_parts(start.cast(), PARTITION_BYTES) },
        })
    }

    /// The whole package in flash, if its description and contents are intact.
    fn kept(&self) -> Option<(Kept, &'static [u8])> {
        let (packages, description) = self.flash.split_at(PARTITION_BYTES - SECTOR);
        let kept = Kept::decode(description)?;
        let bytes = packages.get(..kept.bytes as usize)?;
        (Sha256::digest(bytes).as_slice() == kept.sha256).then_some((kept, bytes))
    }

    /// Replace the package in flash. Needs a stack in internal RAM.
    fn write(&self, bytes: &[u8], description: &[u8]) -> anyhow::Result<()> {
        let mut partition = unsafe { EspPartition::wrap(self.partition) };
        let last = PARTITION_BYTES - SECTOR;
        anyhow::ensure!(bytes.len() <= last && description.len() <= SECTOR, "too large");
        partition.erase(last, SECTOR)?;
        for (index, block) in bytes.chunks(ERASE_BLOCK).enumerate() {
            let at = index * ERASE_BLOCK;
            partition.erase(at, block.len().next_multiple_of(SECTOR))?;
            partition.write(at, block)?;
            // Let the tasks the flash operations held up catch up.
            wait(10);
        }
        anyhow::ensure!(
            self.flash.get(..bytes.len()) == Some(bytes),
            "flash reads back differently"
        );
        partition.write(last, description)?;
        Ok(())
    }
}

/// Write a package on a task of its own with a stack in internal RAM, and wait for it.
fn store(room: &'static Room, bytes: Vec<u8>, kept: &Kept) -> std::result::Result<(), String> {
    let description = kept.encode().ok_or("its address is too long to keep")?;
    let done = Arc::new(Mutex::new(None));
    let result = done.clone();
    spawn_task(c"package-flash", WRITE_STACK, StackIn::Internal, move || {
        let written = room.write(&bytes, &description).map_err(|e| format!("{e:#}"));
        let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
        *result.lock().unwrap_or_else(|e| e.into_inner()) = Some((written, unused));
    })?;
    loop {
        wait(50);
        if let Some((written, unused)) = done.lock().unwrap_or_else(|e| e.into_inner()).take() {
            println!("Display firmware: written to flash, stack {unused} of {WRITE_STACK} unused");
            return written.map_err(|e| format!("cannot write it to flash: {e}"));
        }
    }
}

/// Offer the package that was in flash when the relay started, if it is still the wanted one. Reading and checking it
/// takes about a second; a fetch waits for it.
pub(super) fn load(d: Arc<Device>) {
    let Some(room) = d.package_room else {
        println!("Display firmware: no flash partition for it. Flash this relay over USB once to add one");
        d.with(|r| r.set_no_package_room());
        return;
    };
    d.fetching_package.store(true, Relaxed);
    let task = d.clone();
    let spawned = spawn_task(c"package", STACK, StackIn::Psram, move || {
        let wanted = task.with(|r| r.display_firmware_wanted());
        if let Some(wanted) = wanted
            && let Some((kept, bytes)) = room.kept()
            && kept.source == wanted
        {
            match task.with(|r| r.install_display_firmware(wanted, bytes, kept.sha256, None, seconds())) {
                Ok(text) => println!("Display firmware: {text}, kept in flash"),
                Err(message) => eprintln!("Display firmware: the one in flash is refused: {message}"),
            }
        }
        task.fetching_package.store(false, Relaxed);
    });
    if spawned.is_err() {
        d.fetching_package.store(false, Relaxed);
    }
}

/// Fetch, check and store the package and hand it to the relay. Returns a description for the console.
fn fetch(d: &Device, room: &'static Room, source: &PackageSource) -> std::result::Result<String, String> {
    let label = source.label();
    // A file already in flash under another name, such as after a local fetch of what Politburo names now.
    let known = match source {
        PackageSource::Politburo { sha256, .. } => room.kept().filter(|(kept, _)| kept.sha256 == *sha256),
        PackageSource::Url(_) => None,
    };
    if let Some((kept, bytes)) = known {
        return d.with(|r| r.install_display_firmware(label, bytes, kept.sha256, None, seconds()));
    }
    let downloaded = match source {
        PackageSource::Url(url) => download(url),
        PackageSource::Politburo { to, sha256, bytes } => download_central(to, sha256, *bytes, &d.status.progress),
    };
    // The relay records a refused package itself; other failures are recorded here.
    let failed = |message: String| {
        d.with(|r| r.display_firmware_failed(message.clone(), seconds()));
        message
    };
    let bytes = downloaded.map_err(|e| failed(format!("{e:#}")))?;
    let kept = Kept {
        bytes: bytes.len() as u32,
        sha256: Sha256::digest(&bytes).into(),
        source: label.clone(),
    };
    d.with(|r| r.check_display_firmware(&label, &bytes, &kept.sha256, seconds()))?;
    if room.kept().is_none_or(|(held, _)| held != kept) {
        store(room, bytes, &kept).map_err(failed)?;
    }
    let (_, bytes) = room
        .kept()
        .ok_or_else(|| failed("flash does not hold it as written".into()))?;
    d.with(|r| r.install_display_firmware(label, bytes, kept.sha256, Some(seconds()), seconds()))
}

/// Fetch the package on its own thread and hand it to the relay. Returns false if a fetch is already running.
pub(super) fn start(d: Arc<Device>, source: PackageSource) -> bool {
    let Some(room) = d.package_room else {
        return false;
    };
    if d.fetching_package.swap(true, Relaxed) {
        return false;
    }
    let task = d.clone();
    // A PSRAM stack: the relay methods it calls are RAM-only, and flash is written by a task of its own.
    let spawned = spawn_task(c"package", STACK, StackIn::Psram, move || {
        println!("Display firmware: fetching {}", source.label());
        let began = millis();
        let result = fetch(&task, room, &source);
        task.status.progress.store(0, Relaxed);
        let unused = unsafe { sys::uxTaskGetStackHighWaterMark(core::ptr::null_mut()) };
        match result {
            Ok(text) => {
                task.status.download_failed.store(false, Relaxed);
                println!(
                    "Display firmware: holding {text} in {:.1} s, stack {unused} of {STACK} unused",
                    (millis() - began) as f32 / 1000.0
                );
            }
            Err(message) => {
                task.status.download_failed.store(true, Relaxed);
                // Another source may be wanted by now: that one is fetched at once.
                let again = task.with(|r| r.display_firmware_wanted()) == Some(source.label());
                // Somebody may be waiting next to a remote relay.
                let visit = task.status.visiting.load(Relaxed);
                let wait = if !again {
                    0
                } else if visit {
                    VISIT_RETRY_S
                } else {
                    RETRY_S
                };
                eprintln!("Display firmware: {message}; trying again in {wait} s");
                task.package_retry_at.store((seconds() + wait) as u32, Relaxed);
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
fn download_central(
    to: &crate::upload::Listener,
    sha256: &[u8; 32],
    bytes: u32,
    progress: &AtomicU32,
) -> anyhow::Result<Vec<u8>> {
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
    read_all(&mut http, expected, progress)
}

/// Read the whole answer, at most `limit` bytes.
fn read_all(http: &mut EspHttpConnection, limit: usize, progress: &AtomicU32) -> anyhow::Result<Vec<u8>> {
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
        progress.store(DISPLAY_FIRMWARE + (bytes.len() * 100 / limit.max(1)) as u32, Relaxed);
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

// SPDX-License-Identifier: MIT
#[cfg(target_os = "espidf")]
mod descriptor {
    // The dependency macro expands IDF-version cfgs in the calling crate.
    #![allow(unexpected_cfgs)]
    esp_idf_sys::esp_app_desc!(true);
}

#[cfg(target_os = "espidf")]
fn main() {
    esp_idf_sys::link_patches();
    // Before anything logs: one time format on every console line.
    hopaganda_relay::console::install();
    if let Err(error) = hopaganda_relay::run() {
        eprintln!("Relay startup failed: {error:?}");
    }
    std::thread::sleep(std::time::Duration::from_secs(3));
    esp_idf_svc::hal::reset::restart();
}

#[cfg(not(target_os = "espidf"))]
fn main() {
    eprintln!("Run cargo test on the host. Firmware requires ESP32-S3.");
}

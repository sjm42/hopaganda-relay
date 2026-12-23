// SPDX-License-Identifier: MIT
//! The relay image Politburo assigns: fetched by digest over the device listener into the inactive OTA slot, restarted
//! into at a quiet moment, and followed through the bootloader's trial. The device does the download and the restart;
//! this decides when, and remembers the outcome per digest so a refused or rolled-back image is not tried again.
use crate::{Relay, Result, Store, managed::Mode, settings::Profile, upload::Listener};
use hopaganda_proto::managed::{Fingerprint, FirmwarePackage, PackageState, PackageStatus};
use serde::{Deserialize, Serialize};

/// The image last installed from Politburo and what became of it, in the relay record.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Installed {
    pub(crate) sha256: Fingerprint,
    /// The OTA slot it was written to; empty when it was refused before writing finished.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) slot: String,
    /// Pending, running, rolled back or invalid.
    pub(crate) state: PackageState,
}

/// RAM-only progress.
#[derive(Default)]
pub struct Images {
    failures: u32,
    retry_at: u64,
    /// An image was written in this run: restart into it when quiet.
    restart: bool,
}

/// One image to fetch and install.
pub struct ImageFetch {
    pub to: Listener,
    pub sha256: [u8; 32],
    pub bytes: u32,
}

impl<S: Store> Relay<S> {
    /// The image to fetch now: Politburo names one this relay has not installed, refused or seen roll back, and no
    /// backoff is running.
    pub fn relay_image_due(&self, uptime: u64) -> Option<ImageFetch> {
        let package = self.wanted_image().filter(|_| uptime >= self.images.retry_at)?;
        Some(ImageFetch {
            to: self.download_listener()?,
            sha256: package.sha256.0,
            bytes: package.bytes,
        })
    }

    fn wanted_image(&self) -> Option<FirmwarePackage> {
        if self.mode() != Mode::Managed || self.images.restart {
            return None;
        }
        let m = self.state.managed.as_ref()?;
        let package = m.relay_firmware?;
        let known = m.relay_image.as_ref().is_some_and(|i| i.sha256 == package.sha256);
        (!known).then_some(package)
    }

    /// An image was written, and the relay is about to restart into it or tries it out.
    pub fn relay_image_restarting(&self) -> bool {
        self.images.restart || self.pending_image().is_some()
    }

    /// The Service Wi-Fi to look for now: a remote relay has firmware to fetch, which LoRa is too slow for.
    pub fn service_wifi(&self) -> Option<Profile> {
        self.download_listener().filter(|_| self.via_bridge())?;
        if self.wanted_image().is_none() && self.display_firmware_wanted().is_none() {
            return None;
        }
        let wifi = self.state.managed.as_ref()?.downloads.as_ref()?.wifi.as_ref()?;
        Some(Profile {
            ssid: wifi.ssid.clone(),
            password: wifi.password.clone(),
            ..Profile::default()
        })
    }

    fn record_image(&mut self, installed: Installed, uptime: u64, event: &'static str) -> Result<()> {
        let mut next = self.state.clone();
        if let Some(m) = next.managed.as_mut() {
            m.relay_image = Some(installed);
        }
        self.commit(next)?;
        self.event(uptime, event);
        Ok(())
    }

    /// The image is written to `slot`, verified and set to boot. The relay restarts into it when quiet.
    pub fn relay_image_written(&mut self, sha256: [u8; 32], slot: &str, uptime: u64) -> Result<()> {
        self.images.failures = 0;
        self.images.restart = true;
        let installed = Installed {
            sha256: Fingerprint(sha256),
            slot: slot.into(),
            state: PackageState::Pending,
        };
        self.record_image(installed, uptime, "Relay image written")
    }

    /// The size, digest or image header did not match: not fetched again until Politburo names another file.
    pub fn relay_image_invalid(&mut self, sha256: [u8; 32], uptime: u64) -> Result<()> {
        let installed = Installed {
            sha256: Fingerprint(sha256),
            slot: String::new(),
            state: PackageState::Invalid,
        };
        self.record_image(installed, uptime, "Relay image refused")
    }

    /// The fetch failed on the way: back off. Returns the wait in seconds.
    pub fn relay_image_failed(&mut self, uptime: u64) -> u64 {
        self.images.failures = self.images.failures.saturating_add(1);
        let wait = self.backoff(self.images.failures, None);
        self.images.retry_at = uptime + wait;
        wait
    }

    /// Somebody came with the Service Wi-Fi: earlier failures do not make them wait.
    pub fn visit_started(&mut self) {
        (self.images.failures, self.images.retry_at) = (0, 0);
    }

    /// Whether to restart into a written image now: once, when no display holds a BLE link or a firmware transfer.
    pub fn take_relay_image_restart(&mut self, ble_links: u32, uptime: u64) -> bool {
        if !self.images.restart || ble_links > 0 || self.firmware_transfer_active(uptime) {
            return false;
        }
        self.images.restart = false;
        true
    }

    /// At start, running from `slot`, `on_trial` until it confirms itself. An image left pending in another slot did
    /// not confirm itself and the bootloader returned here. One running from its slot with no trial is running.
    pub fn relay_image_booted(&mut self, slot: &str, on_trial: bool, uptime: u64) {
        let Some(installed) = self.pending_image() else {
            return;
        };
        let outcome = if installed.slot != slot {
            Some((PackageState::RolledBack, "Relay image rolled back"))
        } else if !on_trial {
            Some((PackageState::Running, "Relay image running"))
        } else {
            None
        };
        if let Some((state, event)) = outcome {
            let _ = self.record_image(Installed { state, ..installed }, uptime, event);
        }
    }

    /// The image running from `slot` confirmed itself. Returns whether it is the one from Politburo.
    pub fn relay_image_confirmed(&mut self, slot: &str, uptime: u64) -> bool {
        let Some(installed) = self.pending_image().filter(|i| i.slot == slot) else {
            return false;
        };
        let state = PackageState::Running;
        let _ = self.record_image(Installed { state, ..installed }, uptime, "Relay image running");
        true
    }

    fn pending_image(&self) -> Option<Installed> {
        let installed = self.state.managed.as_ref()?.relay_image.clone()?;
        (installed.state == PackageState::Pending).then_some(installed)
    }

    /// The assigned image and how far the relay has got with it, for `relay/R/status`.
    pub(crate) fn relay_image_status(&self) -> Option<PackageStatus> {
        let m = self.state.managed.as_ref()?;
        let package = m.relay_firmware?;
        let state = m
            .relay_image
            .as_ref()
            .filter(|i| i.sha256 == package.sha256)
            .map_or(PackageState::Fetching, |i| i.state);
        Some(PackageStatus {
            sha256: package.sha256,
            state,
        })
    }
}

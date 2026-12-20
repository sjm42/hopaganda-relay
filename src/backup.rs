// SPDX-License-Identifier: MIT
//! Full backups: the settings and content record, the display associations and the BLE bond store. A replacement
//! relay restored from one takes over the original's identity, so its displays, network and broker know it.
use super::*;
use serde_json::value::RawValue;

/// One entry of the BLE stack's bond store.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bond {
    key: String,
    /// The blob in lowercase hex.
    data: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bonds {
    entries: Vec<Bond>,
    sha256: [u8; 32],
}

/// A full backup as written: the settings archive's two fields, then the displays and bonds.
#[derive(Serialize)]
struct Backup<'a> {
    state: &'a Snapshot,
    sha256: [u8; 32],
    #[serde(skip_serializing_if = "Option::is_none")]
    displays: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bonds: Option<Bonds>,
}

/// A backup as read. One from before full backups has neither displays nor bonds.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredBackup<'a> {
    #[serde(borrow)]
    state: &'a RawValue,
    sha256: [u8; 32],
    #[serde(borrow, default)]
    displays: Option<&'a RawValue>,
    #[serde(default)]
    bonds: Option<Bonds>,
}

/// The settings archive inside a backup, with its state byte for byte as written so its digest still matches.
#[derive(Serialize)]
struct Archive<'a> {
    state: &'a RawValue,
    sha256: [u8; 32],
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn unhex(text: &str) -> Result<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return Err(Error::Malformed);
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2).ok_or(Error::Malformed)?, 16).map_err(|_| Error::Malformed))
        .collect()
}

impl<S: Store> Relay<S> {
    /// Everything needed to rebuild this relay on the same or replacement hardware.
    pub(crate) fn backup(&self) -> Result<Vec<u8>> {
        let state_bytes = serde_json::to_vec(&self.state)?;
        let sha256 = self.store.digest(&state_bytes)?;
        let displays = self.displays_archive()?;
        let displays = displays
            .as_deref()
            .map(serde_json::from_slice::<&RawValue>)
            .transpose()?;
        let entries: Vec<Bond> = self
            .store
            .bonds()?
            .into_iter()
            .map(|(key, data)| Bond { key, data: hex(&data) })
            .collect();
        let bonds = Bonds {
            sha256: self.store.digest(&serde_json::to_vec(&entries)?)?,
            entries,
        };
        let bytes = serde_json::to_vec(&Backup {
            state: &self.state,
            sha256,
            displays,
            bonds: Some(bonds),
        })?;
        if bytes.len() > MAX_BACKUP {
            return Err(Error::TooLarge);
        }
        Ok(bytes)
    }

    /// Check a whole backup, then restore it. With `replacement` it comes from another relay, whose identity this
    /// one takes over from its next start. Nothing is written unless every part checks out.
    pub(crate) fn restore(&mut self, body: &[u8], replacement: bool) -> Result<()> {
        if body.len() > MAX_BACKUP {
            return Err(Error::TooLarge);
        }
        guard_json(body, true)?;
        let extras: StoredBackup<'_> = serde_json::from_slice(body)?;
        // The settings archive is verified as the stored record is.
        let archive = serde_json::to_vec(&Archive {
            state: extras.state,
            sha256: extras.sha256,
        })?;
        let restored = if replacement {
            self.verify_archive_unbounded(&archive, None)?
        } else {
            self.verify_archive_unbounded(&archive, Some(self.id))?
        };
        if replacement && restored.device == self.state.device {
            return Err(Error::Version);
        }
        if !ota_allowed(&restored.firmware, VERSION) {
            return Err(Error::Version);
        }
        let displays = extras.displays.map(|raw| raw.get().as_bytes().to_vec());
        if let Some(bytes) = &displays {
            self.check_displays_archive(bytes)?;
        }
        let bonds = match &extras.bonds {
            Some(bonds) => {
                if self.store.digest(&serde_json::to_vec(&bonds.entries)?)? != bonds.sha256 {
                    return Err(Error::Integrity);
                }
                let entries = bonds
                    .entries
                    .iter()
                    .map(|b| {
                        let valid =
                            !b.key.is_empty() && b.key.len() <= 15 && b.key.bytes().all(|c| c.is_ascii_graphic());
                        if !valid {
                            return Err(Error::Integrity);
                        }
                        Ok((b.key.clone(), unhex(&b.data).map_err(|_| Error::Integrity)?))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Some(entries)
            }
            None => None,
        };
        let device = restored.device.parse::<DeviceId>().map_err(|_| Error::Version)?;
        // Bonds are staged and displays written first: they mean nothing until the settings record names their relay.
        if let Some(bonds) = &bonds {
            self.store.restore_bonds(bonds)?;
        }
        if let Some(bytes) = &displays {
            self.restore_displays(bytes)?;
        }
        if replacement {
            self.store.adopt_identity(device)?;
        }
        self.commit(restored)?;
        Ok(())
    }
}

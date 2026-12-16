// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::{
    handle::RawHandle,
    nvs::{EspCustomNvs, EspCustomNvsPartition, EspDefaultNvs, EspDefaultNvsPartition},
};
use sha2::{Digest, Sha256};

pub(super) struct Nvs(Option<EspCustomNvs>);

impl Store for Nvs {
    fn replace(&mut self, data: &[u8]) -> Result<()> {
        // EspCustomNvs::set_blob first erases the live key. Use IDF's atomic replacement
        // on the managed handle to preserve the previous record across write failures.
        let handle = self.0.as_ref().ok_or(Error::Storage)?.handle();
        if data.len() > MAX_ARCHIVE {
            return Err(Error::TooLarge);
        }
        unsafe {
            check(sys::nvs_set_blob(
                handle,
                c"record".as_ptr(),
                data.as_ptr().cast(),
                data.len(),
            ))?;
            check(sys::nvs_commit(handle))
        }
    }

    fn digest(&self, data: &[u8]) -> Result<[u8; 32]> {
        Ok(Sha256::digest(data).into())
    }
}

fn check(code: i32) -> Result<()> {
    (code == sys::ESP_OK).then_some(()).ok_or(Error::Storage)
}

pub(super) fn maintenance() -> Result<EspDefaultNvs> {
    let partition = EspDefaultNvsPartition::take_with(false).map_err(|_| Error::Storage)?;
    EspDefaultNvs::new(partition, "maintenance", true).map_err(|_| Error::Storage)
}

pub(super) fn load(id: DeviceId, maintenance: &mut EspDefaultNvs) -> Result<Relay<Nvs>> {
    // The marker lives outside the partition being erased. Complete an interrupted reset first.
    if maintenance.get_u8("reset").map_err(|_| Error::Storage)?.unwrap_or(0) != 0 {
        check(unsafe { sys::nvs_flash_erase_partition(c"relay".as_ptr()) })?;
        maintenance.remove("reset").map_err(|_| Error::Storage)?;
    }
    // Check first because EspCustomNvsPartition auto-erases unsupported NVS formats.
    check(unsafe { sys::nvs_flash_init_partition(c"relay".as_ptr()) })?;
    let partition = EspCustomNvsPartition::take("relay").map_err(|_| Error::Storage)?;
    let nvs = EspCustomNvs::new(partition, "relay", true).map_err(|_| Error::Storage)?;
    let mut bytes = Vec::new();
    let record = match nvs.blob_len("record").map_err(|_| Error::Storage)? {
        None => None,
        Some(size @ 1..=MAX_ARCHIVE) => {
            bytes.resize(size, 0);
            Some(
                nvs.get_blob("record", &mut bytes)
                    .map_err(|_| Error::Storage)?
                    .ok_or(Error::Integrity)?,
            )
        }
        Some(_) => return Err(Error::Integrity),
    };
    Relay::open(id, Nvs(Some(nvs)), record)
}

pub(super) fn restricted(id: DeviceId) -> Result<Relay<Nvs>> {
    Relay::open(id, Nvs(None), None)
}

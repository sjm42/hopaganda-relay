// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::{
    handle::RawHandle,
    nvs::{EspCustomNvs, EspCustomNvsPartition, EspDefaultNvs, EspDefaultNvsPartition},
};
use hopaganda_proto::managed::{Fingerprint, PairingMark};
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

    fn replace_displays(&mut self, data: &[u8]) -> Result<()> {
        let handle = self.0.as_ref().ok_or(Error::Storage)?.handle();
        if data.len() > MAX_ARCHIVE {
            return Err(Error::TooLarge);
        }
        unsafe {
            check(sys::nvs_set_blob(
                handle,
                c"displays".as_ptr(),
                data.as_ptr().cast(),
                data.len(),
            ))?;
            check(sys::nvs_commit(handle))
        }
    }

    fn digest(&self, data: &[u8]) -> Result<[u8; 32]> {
        Ok(Sha256::digest(data).into())
    }

    fn salt(&mut self) -> [u8; 16] {
        let mut salt = [0; 16];
        unsafe { sys::esp_fill_random(salt.as_mut_ptr().cast(), salt.len()) };
        salt
    }

    fn display_bond(&self, address: Address) -> Option<Fingerprint> {
        let mut bytes = address.bytes;
        bytes.reverse();
        let key = sys::ble_store_key_sec {
            peer_addr: sys::ble_addr_t {
                type_: if address.random {
                    sys::BLE_ADDR_RANDOM
                } else {
                    sys::BLE_ADDR_PUBLIC
                } as u8,
                val: bytes,
            },
            idx: 0,
        };
        let mut bond = sys::ble_store_value_sec::default();
        let found = unsafe { sys::ble_store_read_our_sec(&key, &mut bond) } == 0;
        if !found || bond.ltk_present() == 0 || bond.authenticated() == 0 || bond.sc() == 0 {
            return None;
        }
        self.digest(&bond.ltk).ok().map(Fingerprint)
    }

    fn bonds(&self) -> Result<Vec<(String, Vec<u8>)>> {
        read_bonds()
    }

    fn restore_bonds(&mut self, bonds: &[(String, Vec<u8>)]) -> Result<()> {
        let handle = self.0.as_ref().ok_or(Error::Storage)?.handle();
        let staged = stage(bonds)?;
        unsafe {
            check(sys::nvs_set_blob(
                handle,
                STAGED_BONDS.as_ptr(),
                staged.as_ptr().cast(),
                staged.len(),
            ))?;
            check(sys::nvs_commit(handle))
        }
    }

    fn adopt_identity(&mut self, id: DeviceId) -> Result<()> {
        // The device holds the maintenance namespace open already; a second handle is fine for NVS.
        let mut handle = 0;
        check(unsafe { sys::nvs_open(c"maintenance".as_ptr(), sys::nvs_open_mode_t_NVS_READWRITE, &mut handle) })?;
        let written = unsafe {
            check(sys::nvs_set_blob(
                handle,
                c"identity".as_ptr(),
                id.0.as_ptr().cast(),
                id.0.len(),
            ))
            .and_then(|()| check(sys::nvs_commit(handle)))
        };
        unsafe { sys::nvs_close(handle) };
        written
    }

    fn uploaded_backup(&self) -> Option<[u8; 32]> {
        let mut digest = [0; 32];
        let read = self.0.as_ref()?.get_blob(UPLOADED, &mut digest).ok().flatten()?;
        (read.len() == 32).then_some(digest)
    }

    fn set_uploaded_backup(&mut self, digest: [u8; 32]) -> Result<()> {
        let nvs = self.0.as_mut().ok_or(Error::Storage)?;
        nvs.set_blob(UPLOADED, &digest).map_err(|_| Error::Storage)
    }

    fn radio_enabled(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|nvs| matches!(nvs.get_u8(RADIO_ENABLED), Ok(Some(1))))
    }

    fn set_radio_enabled(&mut self, enabled: bool) -> Result<()> {
        let nvs = self.0.as_mut().ok_or(Error::Storage)?;
        nvs.set_u8(RADIO_ENABLED, enabled.into()).map_err(|_| Error::Storage)
    }

    fn radio_links(&self) -> Option<Vec<u8>> {
        read(self.0.as_ref()?, RADIO_LINKS).ok().flatten()
    }

    fn set_radio_links(&mut self, links: Option<&[u8]>) -> Result<()> {
        let nvs = self.0.as_mut().ok_or(Error::Storage)?;
        match links {
            Some(links) => nvs.set_blob(RADIO_LINKS, links),
            None => nvs.remove(RADIO_LINKS).map(|_| ()),
        }
        .map_err(|_| Error::Storage)
    }
}

/// The SHA-256 of the last full backup Politburo acknowledged.
const UPLOADED: &str = "uploaded";
const RADIO_ENABLED: &str = "radio_on";
const RADIO_LINKS: &str = "radio_link";
/// Bonds from a restore, applied at the next start before the BLE stack opens its store.
const STAGED_BONDS: &std::ffi::CStr = c"bonds";
/// The base MAC of the relay this one replaces, in the maintenance namespace beside the reset marker.
const IDENTITY: &str = "identity";
const BOND_NAMESPACE: &std::ffi::CStr = c"nimble_bond";

/// Bond entries as one blob: per entry a key length byte, the key, a little-endian u16 length and the data.
fn stage(bonds: &[(String, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for (key, data) in bonds {
        let length = u16::try_from(data.len()).map_err(|_| Error::TooLarge)?;
        if key.is_empty() || key.len() > 15 || !key.is_ascii() {
            return Err(Error::Malformed);
        }
        out.push(key.len() as u8);
        out.extend_from_slice(key.as_bytes());
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(data);
    }
    Ok(out)
}

fn unstage(mut bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut bonds = Vec::new();
    while let Some((&key_len, rest)) = bytes.split_first() {
        let (key, rest) = rest.split_at_checked(key_len.into()).ok_or(Error::Integrity)?;
        let (length, rest) = rest.split_first_chunk::<2>().ok_or(Error::Integrity)?;
        let (data, rest) = rest
            .split_at_checked(u16::from_le_bytes(*length).into())
            .ok_or(Error::Integrity)?;
        bonds.push((
            String::from_utf8(key.to_vec()).map_err(|_| Error::Integrity)?,
            data.to_vec(),
        ));
        bytes = rest;
    }
    Ok(bonds)
}

/// Every blob in NimBLE's bond namespace: keys, IRKs and peer records.
fn read_bonds() -> Result<Vec<(String, Vec<u8>)>> {
    let mut keys = Vec::new();
    let mut iterator: sys::nvs_iterator_t = std::ptr::null_mut();
    let mut found = unsafe {
        sys::nvs_entry_find(
            c"nvs".as_ptr(),
            BOND_NAMESPACE.as_ptr(),
            sys::nvs_type_t_NVS_TYPE_BLOB,
            &mut iterator,
        )
    };
    while found == sys::ESP_OK {
        let mut info = sys::nvs_entry_info_t::default();
        if unsafe { sys::nvs_entry_info(iterator, &mut info) } == sys::ESP_OK {
            let key = unsafe { std::ffi::CStr::from_ptr(info.key.as_ptr()) };
            keys.push(key.to_owned());
        }
        found = unsafe { sys::nvs_entry_next(&mut iterator) };
    }
    unsafe { sys::nvs_release_iterator(iterator) };
    if found != sys::ESP_ERR_NVS_NOT_FOUND {
        return Err(Error::Storage);
    }
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut handle = 0;
    check(unsafe { sys::nvs_open(BOND_NAMESPACE.as_ptr(), sys::nvs_open_mode_t_NVS_READONLY, &mut handle) })?;
    let read = keys
        .iter()
        .map(|key| {
            let mut size = 0;
            check(unsafe { sys::nvs_get_blob(handle, key.as_ptr(), std::ptr::null_mut(), &mut size) })?;
            let mut data = vec![0u8; size];
            check(unsafe { sys::nvs_get_blob(handle, key.as_ptr(), data.as_mut_ptr().cast(), &mut size) })?;
            data.truncate(size);
            Ok((key.to_string_lossy().into_owned(), data))
        })
        .collect();
    unsafe { sys::nvs_close(handle) };
    read
}

/// Replace NimBLE's bond store with entries staged by a restore. Runs before the BLE stack starts.
fn apply_staged_bonds(relay: &EspCustomNvs) -> Result<()> {
    let Some(staged) = read(relay, "bonds")? else {
        return Ok(());
    };
    let bonds = unstage(&staged)?;
    let mut handle = 0;
    check(unsafe { sys::nvs_open(BOND_NAMESPACE.as_ptr(), sys::nvs_open_mode_t_NVS_READWRITE, &mut handle) })?;
    let written = (|| {
        check(unsafe { sys::nvs_erase_all(handle) })?;
        for (key, data) in &bonds {
            let key = std::ffi::CString::new(key.as_str()).map_err(|_| Error::Integrity)?;
            check(unsafe { sys::nvs_set_blob(handle, key.as_ptr(), data.as_ptr().cast(), data.len()) })?;
        }
        check(unsafe { sys::nvs_commit(handle) })
    })();
    unsafe { sys::nvs_close(handle) };
    written?;
    check(unsafe { sys::nvs_erase_key(relay.handle(), STAGED_BONDS.as_ptr()) })?;
    check(unsafe { sys::nvs_commit(relay.handle()) })?;
    println!("Restored {} BLE bond store entries", bonds.len());
    Ok(())
}

/// The identity this relay took over from the one it replaces, if any. Read before Wi-Fi and BLE start. A pending
/// factory reset drops it.
pub(super) fn identity(maintenance: &EspDefaultNvs) -> Option<DeviceId> {
    if maintenance.get_u8("reset").ok().flatten().unwrap_or(0) != 0 {
        return None;
    }
    let mut mac = [0u8; 6];
    let bytes = maintenance.get_blob(IDENTITY, &mut mac).ok().flatten()?;
    (bytes.len() == 6).then_some(DeviceId(mac))
}

fn check(code: i32) -> Result<()> {
    (code == sys::ESP_OK).then_some(()).ok_or(Error::Storage)
}

/// In the maintenance storage: the mark of the pairing whose bridge this remote relay has reached.
const REACHED: &str = "bridge";

pub(super) fn reached_bridge(maintenance: &EspDefaultNvs) -> Option<PairingMark> {
    let mut buffer = [0; 8];
    let mark = maintenance.get_blob(REACHED, &mut buffer).ok()??;
    mark.try_into().ok().map(PairingMark)
}

pub(super) fn set_reached_bridge(maintenance: &mut EspDefaultNvs, mark: PairingMark) -> Result<()> {
    maintenance.set_blob(REACHED, &mark.0).map_err(|_| Error::Storage)
}

pub(super) fn maintenance() -> Result<EspDefaultNvs> {
    let partition = EspDefaultNvsPartition::take_with(false).map_err(|_| Error::Storage)?;
    EspDefaultNvs::new(partition, "maintenance", true).map_err(|_| Error::Storage)
}

pub(super) fn load(id: DeviceId, maintenance: &mut EspDefaultNvs) -> Result<Relay<Nvs>> {
    // The marker lives outside the partition being erased. Complete an interrupted reset first.
    if maintenance.get_u8("reset").map_err(|_| Error::Storage)?.unwrap_or(0) != 0 {
        check(unsafe { sys::nvs_flash_erase_partition(c"relay".as_ptr()) })?;
        forget_all_bonds()?;
        // Back to the hardware's own identity from the next start.
        maintenance.remove(IDENTITY).map_err(|_| Error::Storage)?;
        maintenance.remove("reset").map_err(|_| Error::Storage)?;
    }
    // Check first because EspCustomNvsPartition auto-erases unsupported NVS formats.
    check(unsafe { sys::nvs_flash_init_partition(c"relay".as_ptr()) })?;
    let partition = EspCustomNvsPartition::take("relay").map_err(|_| Error::Storage)?;
    let nvs = EspCustomNvs::new(partition, "relay", true).map_err(|_| Error::Storage)?;
    if let Err(e) = apply_staged_bonds(&nvs) {
        eprintln!("Restored BLE bonds not applied ({e:?})");
    }
    let record = read(&nvs, "record")?;
    // An unreadable association record locks display changes but never blocks content and settings.
    let displays = read(&nvs, "displays");
    let mut relay = Relay::open(id, Nvs(Some(nvs)), record.as_deref())?;
    match displays {
        Ok(displays) => relay.load_displays(displays.as_deref()),
        Err(_) => relay.load_displays(Some(&[])),
    }
    Ok(relay)
}

fn read(nvs: &EspCustomNvs, key: &str) -> Result<Option<Vec<u8>>> {
    match nvs.blob_len(key).map_err(|_| Error::Storage)? {
        None => Ok(None),
        Some(size @ 1..=MAX_ARCHIVE) => {
            let mut bytes = vec![0; size];
            let len = nvs
                .get_blob(key, &mut bytes)
                .map_err(|_| Error::Storage)?
                .ok_or(Error::Integrity)?
                .len();
            bytes.truncate(len);
            Ok(Some(bytes))
        }
        Some(_) => Err(Error::Integrity),
    }
}

/// Erase NimBLE's bond store in the default NVS before the BLE stack starts.
fn forget_all_bonds() -> Result<()> {
    let mut handle = 0;
    let opened = unsafe { sys::nvs_open(c"nimble_bond".as_ptr(), sys::nvs_open_mode_t_NVS_READWRITE, &mut handle) };
    check(opened)?;
    let result = unsafe { check(sys::nvs_erase_all(handle)).and_then(|()| check(sys::nvs_commit(handle))) };
    unsafe { sys::nvs_close(handle) };
    result
}

pub(super) fn restricted(id: DeviceId) -> Result<Relay<Nvs>> {
    Relay::open(id, Nvs(None), None)
}

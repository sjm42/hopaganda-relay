// SPDX-License-Identifier: MIT
//! The display firmware package kept in flash: which file it is, in the partition's last sector. That sector is erased
//! before a new package is written and written after it, so a package cut off halfway is never taken for a whole one.
use hopaganda_proto::firmware::MAX_PACKAGE_BYTES;
use sha2::{Digest, Sha256};

/// Flash erase unit, and the size of the description.
pub const SECTOR: usize = 4096;
/// The partition: the largest package and its description.
pub const PARTITION_BYTES: usize = MAX_PACKAGE_BYTES as usize + SECTOR;
const MAGIC: &[u8; 5] = b"HGPK\x01";
const MAX_SOURCE: usize = 512;

/// The package a relay's flash holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Kept {
    pub bytes: u32,
    pub sha256: [u8; 32],
    /// Where it came from, as [`PackageSource::label`](crate::PackageSource::label) names it.
    pub source: String,
}

impl Kept {
    /// The description as written to flash. `None` for a source too long to describe.
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.source.len() > MAX_SOURCE {
            return None;
        }
        let mut out = MAGIC.to_vec();
        out.extend(self.bytes.to_le_bytes());
        out.extend(self.sha256);
        out.extend((self.source.len() as u16).to_le_bytes());
        out.extend(self.source.as_bytes());
        out.extend(Sha256::digest(&out));
        Some(out)
    }

    /// Read a description. `None` when there is none, or a damaged one.
    pub fn decode(sector: &[u8]) -> Option<Self> {
        let rest = sector.strip_prefix(MAGIC)?;
        let (bytes, rest) = rest.split_first_chunk::<4>()?;
        let (sha256, rest) = rest.split_first_chunk::<32>()?;
        let (length, rest) = rest.split_first_chunk::<2>()?;
        let (source, rest) = rest.split_at_checked(u16::from_le_bytes(*length).into())?;
        let described = sector.len() - rest.len();
        if rest.get(..32)? != Sha256::digest(&sector[..described]).as_slice() {
            return None;
        }
        let bytes = u32::from_le_bytes(*bytes);
        (bytes > 0 && bytes <= MAX_PACKAGE_BYTES).then_some(())?;
        Some(Self {
            bytes,
            sha256: *sha256,
            source: str::from_utf8(source).ok()?.to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_the_package_in_flash() {
        let kept = Kept {
            bytes: 1_401_601,
            sha256: [7; 32],
            source: "http://192.0.2.1/firmware-disp.hgfw".into(),
        };
        let mut sector = kept.encode().unwrap();
        sector.resize(SECTOR, 0xff);
        assert_eq!(Kept::decode(&sector), Some(kept.clone()));
        for at in [0, 4, 6, 20, 41, 50, 100] {
            let mut bad = sector.clone();
            bad[at] ^= 1;
            assert_eq!(Kept::decode(&bad), None, "byte {at}");
        }
        assert_eq!(Kept::decode(&[0xff; SECTOR]), None);
        assert_eq!(Kept::decode(&sector[..60]), None);
        let long = Kept {
            source: "x".repeat(513),
            ..kept.clone()
        };
        assert_eq!(long.encode(), None);
        let large = Kept {
            bytes: MAX_PACKAGE_BYTES + 1,
            ..kept
        };
        assert_eq!(Kept::decode(&large.encode().unwrap()), None);
        assert_eq!(PARTITION_BYTES, 5 << 20);
    }
}

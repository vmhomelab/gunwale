//! The package format of the Chrome Web Store and of Edge Add-ons (CRX3).
//!
//! A package is `Cr24`, the version 3, a header and a ZIP archive. The header carries public keys and
//! signatures. The id of an extension is made from the key of its developer, so a package that this
//! key signed can only be the extension with that id: nobody else can make one, not even the store.

use sha2::{Digest, Sha256};

const MAGIC: &[u8; 4] = b"Cr24";
const SIGNED_CONTEXT: &[u8] = b"CRX3 SignedData\x00";
/// Fields of `CrxFileHeader`, and of the messages in it.
const FIELD_RSA_PROOF: u64 = 2;
const FIELD_SIGNED_HEADER: u64 = 10_000;
const FIELD_KEY: u64 = 1;
const FIELD_SIGNATURE: u64 = 2;
const FIELD_ID: u64 = 1;
/// Letters in the id of an extension.
pub const ID_LEN: usize = 32;

/// A package whose header is well formed. Its signature is checked with [`Package::digest`].
#[derive(Debug, PartialEq, Eq)]
pub struct Package<'a> {
    pub id: String,
    /// Public key of the developer (`SubjectPublicKeyInfo`, DER).
    pub key: &'a [u8],
    pub signature: &'a [u8],
    signed_header: &'a [u8],
    /// The ZIP archive.
    pub archive: &'a [u8],
}

/// Whether the file starts like a package, and is not a plain ZIP archive.
pub fn is_package(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// 32 letters from `a` to `p`.
pub fn is_id(text: &str) -> bool {
    text.len() == ID_LEN && text.bytes().all(|b| matches!(b, b'a'..=b'p'))
}

fn id_of(hash: &[u8]) -> String {
    hash.iter().take(ID_LEN / 2).flat_map(|b| [b >> 4, b & 15]).map(|n| char::from(b'a' + n)).collect()
}

/// The id that belongs to a public key.
pub fn id_of_key(key: &[u8]) -> String {
    id_of(&Sha256::digest(key))
}

/// The fields of a protobuf message that carry bytes. Nothing after a broken one is read.
struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn number(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = self.0.split_first()?;
            self.0 = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let tag = self.number()?;
        // Wire type 2: a length and that many bytes. The header has no other kind.
        if tag & 7 != 2 {
            return None;
        }
        let len = usize::try_from(self.number()?).ok()?;
        let (value, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some((tag >> 3, value))
    }
}

fn field(message: &[u8], number: u64) -> Option<&[u8]> {
    Fields(message).find(|(n, _)| *n == number).map(|(_, value)| value)
}

impl<'a> Package<'a> {
    /// Read the header. `None`: not a package of version 3, or its id has no key.
    pub fn open(bytes: &'a [u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(MAGIC)?;
        let (version, rest) = rest.split_first_chunk::<4>()?;
        let (header_len, rest) = rest.split_first_chunk::<4>()?;
        if u32::from_le_bytes(*version) != 3 {
            return None;
        }
        let (header, archive) = rest.split_at_checked(usize::try_from(u32::from_le_bytes(*header_len)).ok()?)?;
        let signed_header = field(header, FIELD_SIGNED_HEADER)?;
        let id = id_of(field(signed_header, FIELD_ID).filter(|raw| raw.len() == ID_LEN / 2)?);
        // The store signs too, with keys of its own: only the one that makes the id counts.
        let (key, signature) = Fields(header)
            .filter(|(n, _)| *n == FIELD_RSA_PROOF)
            .filter_map(|(_, proof)| Some((field(proof, FIELD_KEY)?, field(proof, FIELD_SIGNATURE)?)))
            .find(|(key, _)| id_of_key(key) == id)?;
        Some(Self { id, key, signature, signed_header, archive })
    }

    /// What the developer signed (SHA-256).
    pub fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(SIGNED_CONTEXT);
        hash.update((self.signed_header.len() as u32).to_le_bytes());
        hash.update(self.signed_header);
        hash.update(self.archive);
        hash.finalize().into()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn put(out: &mut Vec<u8>, number: u64, value: &[u8]) {
        for mut n in [number << 3 | 2, value.len() as u64] {
            while n >= 0x80 {
                out.push(n as u8 | 0x80);
                n >>= 7;
            }
            out.push(n as u8);
        }
        out.extend_from_slice(value);
    }

    /// A package with a proof of the store before the one of `key`.
    pub(crate) fn package(key: &[u8], signature: &[u8], archive: &[u8]) -> Vec<u8> {
        let mut signed = Vec::new();
        put(&mut signed, FIELD_ID, &Sha256::digest(key)[..16]);
        let mut header = Vec::new();
        for (key, signature) in [(&b"key of the store"[..], &b"other"[..]), (key, signature)] {
            let mut proof = Vec::new();
            put(&mut proof, FIELD_KEY, key);
            put(&mut proof, FIELD_SIGNATURE, signature);
            put(&mut header, FIELD_RSA_PROOF, &proof);
        }
        put(&mut header, FIELD_SIGNED_HEADER, &signed);
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(archive);
        out
    }

    #[test]
    fn the_key_of_the_developer_is_found_among_the_others() {
        let bytes = package(b"developer", b"signature", b"PK..");
        assert!(is_package(&bytes) && !is_package(b"PK\x03\x04"));
        let p = Package::open(&bytes).unwrap();
        assert_eq!((p.key, p.signature, p.archive), (&b"developer"[..], &b"signature"[..], &b"PK.."[..]));
        assert_eq!(p.id, id_of_key(b"developer"));
        assert!(is_id(&p.id));
    }

    #[test]
    fn an_id_without_its_key_is_refused() {
        let good = package(b"developer", b"signature", b"PK..");
        let at = good.windows(9).position(|w| w == b"developer").unwrap();
        let mut bad = good.clone();
        bad[at] = b'D';
        assert_eq!(Package::open(&bad), None);
        let mut version_2 = good.clone();
        version_2[4] = 2;
        assert_eq!(Package::open(&version_2), None);
        for cut in 0..good.len() - 4 {
            assert_eq!(Package::open(&good[..cut]), None, "{cut}");
        }
    }

    #[test]
    fn the_digest_covers_the_archive_and_the_header() {
        let digest = |archive: &[u8]| Package::open(&package(b"k", b"s", archive)).unwrap().digest();
        assert_eq!(digest(b"PK1"), digest(b"PK1"));
        assert_ne!(digest(b"PK1"), digest(b"PK2"));
    }

    #[test]
    fn ids_are_32_letters_up_to_p() {
        assert!(is_id("ddkjiahejlhfcafbddmgiahcphecmpfh"));
        for text in [
            "",
            "ddkjiahejlhfcafbddmgiahcphecmpf",
            "ddkjiahejlhfcafbddmgiahcphecmpfz",
            "DDKJIAHEJLHFCAFBDDMGIAHCPHECMPFH",
            "../jiahejlhfcafbddmgiahcphecmpfh",
        ] {
            assert!(!is_id(text), "{text}");
        }
    }
}

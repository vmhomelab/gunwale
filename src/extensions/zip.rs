//! Reads the ZIP archive inside a package of an extension.
//!
//! Only what those archives use: stored and deflated files, no encryption, no ZIP64. Every number in
//! the archive comes from outside, so each one is checked before it is used, and a name can never
//! lead out of the folder that the files go to.

use std::path::PathBuf;

/// Largest sum of the files in one package.
const MAX_UNPACKED: u64 = 512 * 1024 * 1024;
const MAX_FILES: usize = 20_000;

const END_SIGNATURE: u32 = 0x0605_4b50;
const ENTRY_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const END_SIZE: usize = 22;
/// The end record may be followed by a comment of this length.
const MAX_COMMENT: usize = 0xffff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipError {
    /// Not an archive, or a damaged one.
    Damaged,
    TooLarge,
}

struct Entry {
    path: PathBuf,
    deflated: bool,
    packed: usize,
    size: usize,
    local: usize,
}

/// The files of an archive that stays in memory. They are inflated one at a time.
pub struct Archive<'a> {
    bytes: &'a [u8],
    entries: Vec<Entry>,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
    let raw = bytes.get(at..at.checked_add(2)?)?;
    Some(usize::from(u16::from_le_bytes(raw.try_into().ok()?)))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let raw = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(raw.try_into().ok()?))
}

fn size_at(bytes: &[u8], at: usize) -> Option<usize> {
    // All ones means ZIP64, which no package needs.
    u32_at(bytes, at).filter(|n| *n != u32::MAX).and_then(|n| usize::try_from(n).ok())
}

/// Names that Windows gives to devices, whatever their ending.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let numbered = ["com", "lpt"].iter().any(|device| {
        let Some((name, number)) = stem.split_at_checked(3) else { return false };
        // Windows takes the small raised numbers for numbers too.
        let mut rest = number.chars();
        let is_number = matches!((rest.next(), rest.next()), (Some('0'..='9' | '¹' | '²' | '³'), None));
        name.eq_ignore_ascii_case(device) && is_number
    });
    numbered || ["con", "prn", "aux", "nul", "conin$", "conout$"].iter().any(|d| stem.eq_ignore_ascii_case(d))
}

/// The name as a relative path, or `None` when it could lead somewhere else.
pub fn safe_path(name: &str) -> Option<PathBuf> {
    let mut path = PathBuf::new();
    for part in name.split('/') {
        let bad = part.is_empty()
            || part == "."
            || part == ".."
            || part.ends_with(['.', ' '])
            || part.chars().any(|c| c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
            || is_device(part);
        if bad {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

impl<'a> Archive<'a> {
    /// Read the list of files. A name that is not safe makes the whole archive a damaged one.
    pub fn open(bytes: &'a [u8]) -> Result<Self, ZipError> {
        let entries = Self::read_list(bytes).ok_or(ZipError::Damaged)?;
        // Each file has its own place in the archive. Many that share one would make a small archive
        // cost hours of work.
        let packed: u64 = entries.iter().map(|e| e.packed as u64).sum();
        if packed > bytes.len() as u64 {
            return Err(ZipError::Damaged);
        }
        let total: u64 = entries.iter().map(|e| e.size as u64).sum();
        if total > MAX_UNPACKED || entries.len() > MAX_FILES {
            return Err(ZipError::TooLarge);
        }
        Ok(Self { bytes, entries })
    }

    fn read_list(bytes: &[u8]) -> Option<Vec<Entry>> {
        let last = bytes.len().checked_sub(END_SIZE)?;
        let end =
            (last.saturating_sub(MAX_COMMENT)..=last).rev().find(|at| u32_at(bytes, *at) == Some(END_SIGNATURE))?;
        let count = u16_at(bytes, end + 10)?;
        let mut at = size_at(bytes, end + 16)?;
        let mut entries = Vec::with_capacity(count.min(MAX_FILES));
        for _ in 0..count {
            if u32_at(bytes, at)? != ENTRY_SIGNATURE {
                return None;
            }
            let (flags, method) = (u16_at(bytes, at + 8)?, u16_at(bytes, at + 10)?);
            let (packed, size) = (size_at(bytes, at + 20)?, size_at(bytes, at + 24)?);
            let (name_len, extra, comment) =
                (u16_at(bytes, at + 28)?, u16_at(bytes, at + 30)?, u16_at(bytes, at + 32)?);
            let local = size_at(bytes, at + 42)?;
            let name = std::str::from_utf8(bytes.get(at + 46..at + 46 + name_len)?).ok()?;
            at += 46 + name_len + extra + comment;
            if name.ends_with('/') {
                continue; // a folder: they are made for the files in them
            }
            // Bit 0: encrypted. A stored file is as large as it says, or the sum of the sizes means
            // nothing.
            if flags & 1 != 0 || !matches!(method, 0 | 8) || (method == 0 && packed != size) {
                return None;
            }
            entries.push(Entry { path: safe_path(name)?, deflated: method == 8, packed, size, local });
        }
        Some(entries)
    }

    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.entries.iter().map(|e| &e.path)
    }

    /// The file at this place in [`paths`](Self::paths). One after the other, so that only one is in
    /// memory unpacked.
    pub fn read(&self, at: usize) -> Result<Vec<u8>, ZipError> {
        self.entries.get(at).and_then(|entry| self.unpack(entry)).ok_or(ZipError::Damaged)
    }

    /// Each file with its place.
    pub fn files(&self) -> impl Iterator<Item = (&PathBuf, Result<Vec<u8>, ZipError>)> {
        self.paths().enumerate().map(|(at, path)| (path, self.read(at)))
    }

    fn unpack(&self, entry: &Entry) -> Option<Vec<u8>> {
        if u32_at(self.bytes, entry.local)? != LOCAL_SIGNATURE {
            return None;
        }
        let start = entry.local + 30 + u16_at(self.bytes, entry.local + 26)? + u16_at(self.bytes, entry.local + 28)?;
        let packed = self.bytes.get(start..start.checked_add(entry.packed)?)?;
        let data = if entry.deflated {
            miniz_oxide::inflate::decompress_to_vec_with_limit(packed, entry.size).ok()?
        } else {
            packed.to_vec()
        };
        (data.len() == entry.size).then_some(data)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An archive with these files, every second one deflated.
    pub(crate) fn pack(files: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut out, mut list) = (Vec::new(), Vec::new());
        for (i, (name, data)) in files.iter().enumerate() {
            let method: u16 = if i % 2 == 0 { 0 } else { 8 };
            let packed = if method == 8 { miniz_oxide::deflate::compress_to_vec(data, 6) } else { data.to_vec() };
            let local = out.len() as u32;
            let mut common = Vec::new();
            for n in [20, 0, method, 0, 0] {
                common.extend_from_slice(&n.to_le_bytes());
            }
            for n in [0, packed.len() as u32, data.len() as u32] {
                common.extend_from_slice(&n.to_le_bytes());
            }
            common.extend_from_slice(&(name.len() as u16).to_le_bytes());
            common.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&LOCAL_SIGNATURE.to_le_bytes());
            out.extend_from_slice(&common);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&packed);
            list.extend_from_slice(&ENTRY_SIGNATURE.to_le_bytes());
            list.extend_from_slice(&20u16.to_le_bytes());
            list.extend_from_slice(&common);
            list.extend_from_slice(&[0; 10]);
            list.extend_from_slice(&local.to_le_bytes());
            list.extend_from_slice(name.as_bytes());
        }
        let at = out.len() as u32;
        out.extend_from_slice(&list);
        out.extend_from_slice(&END_SIGNATURE.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(list.len() as u32).to_le_bytes());
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&[0; 2]);
        out
    }

    /// Where the first entry of the list begins.
    fn list_of(zip: &[u8]) -> usize {
        u32_at(zip, zip.len() - END_SIZE + 16).unwrap() as usize
    }

    #[test]
    fn a_stored_file_can_not_lie_about_its_size() {
        let mut zip = pack(&[("a", b"0123456789")]);
        assert!(Archive::open(&zip).is_ok());
        let size = list_of(&zip) + 24;
        zip[size..size + 4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(Archive::open(&zip).err(), Some(ZipError::Damaged));
    }

    #[test]
    fn files_can_not_share_their_place_in_the_archive() {
        // The list names the same large file again and again.
        let data = vec![7u8; 60_000];
        let zip = pack(&[("a", &data)]);
        let (list, end) = (list_of(&zip), zip.len() - END_SIZE);
        let mut many = zip[..list].to_vec();
        (0..200).for_each(|_| many.extend_from_slice(&zip[list..end]));
        many.extend_from_slice(&zip[end..]);
        let at = many.len() - END_SIZE;
        many[at + 8..at + 10].copy_from_slice(&200u16.to_le_bytes());
        many[at + 10..at + 12].copy_from_slice(&200u16.to_le_bytes());
        assert_eq!(Archive::open(&many).err(), Some(ZipError::Damaged));
    }

    #[test]
    fn stored_and_deflated_files_come_out_whole() {
        let long = b"abc ".repeat(5_000);
        let zip = pack(&[("manifest.json", b"{}"), ("js/a.js", &long), ("img/", b"")]);
        let archive = Archive::open(&zip).unwrap();
        let files: Vec<_> = archive.files().map(|(p, d)| (p.clone(), d.unwrap())).collect();
        assert_eq!(files.len(), 2, "a folder is not a file");
        assert_eq!(files[0], (PathBuf::from("manifest.json"), b"{}".to_vec()));
        assert_eq!(files[1], (PathBuf::from("js").join("a.js"), long));
    }

    #[test]
    fn a_name_never_leads_out_of_the_folder() {
        for name in [
            "../evil",
            "a/../../evil",
            "/etc/passwd",
            "C:/evil",
            "a\\..\\evil",
            "a//b",
            "./a",
            "nul",
            "CONIN$",
            "a/com¹.js",
            "COM1.txt",
            "a/con.js",
            "file:stream",
            "name.",
            "name ",
            "bad\u{0}name",
            "",
        ] {
            assert_eq!(safe_path(name), None, "{name:?}");
            assert!(name.is_empty() || Archive::open(&pack(&[(name, b"x")])).is_err(), "{name:?}");
        }
        for name in
            ["_locales/pt_BR/messages.json", "a.b/c-d.js", "console.js", "company/com.js", "comx1", "com¼.js", "com¹2"]
        {
            assert!(safe_path(name).is_some(), "{name}");
        }
    }

    #[test]
    fn a_damaged_archive_is_refused_and_never_ends_the_program() {
        let zip = pack(&[("a", b"first"), ("b", b"second second second")]);
        for cut in 0..zip.len() {
            let _ = Archive::open(&zip[..cut]).map(|a| a.files().for_each(drop));
        }
        for at in 0..zip.len() {
            for value in [0x00, 0x7f, 0xff] {
                let mut broken = zip.clone();
                broken[at] = value;
                let _ = Archive::open(&broken).map(|a| a.files().for_each(drop));
            }
        }
        assert!(Archive::open(b"").is_err() && Archive::open(b"PK not a zip at all, but long enough").is_err());
    }

    #[test]
    fn a_file_that_grows_over_its_size_is_refused() {
        let mut zip = pack(&[("a", b""), ("bomb", &[0u8; 100_000])]);
        let list = zip.windows(4).rposition(|w| w == ENTRY_SIGNATURE.to_le_bytes()).unwrap();
        zip[list + 24..list + 28].copy_from_slice(&10u32.to_le_bytes());
        let archive = Archive::open(&zip).unwrap();
        assert_eq!(archive.files().last().unwrap().1, Err(ZipError::Damaged));
        zip[list + 24..list + 28].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
        assert!(matches!(Archive::open(&zip), Err(ZipError::TooLarge)));
    }
}

//! File checksums through Windows' own hashing (CNG), so no extra crates.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Security::Cryptography::{
    BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_MD5_ALGORITHM, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS, BCRYPT_SHA1_ALGORITHM,
    BCRYPT_SHA256_ALGORITHM, BCRYPT_SHA512_ALGORITHM, BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash,
    BCryptFinishHash, BCryptHashData, BCryptOpenAlgorithmProvider,
};
use windows::core::PCWSTR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashKind {
    Md5,
    Sha1,
    Sha256,
    Sha512,
}

impl HashKind {
    pub const ALL: [HashKind; 4] = [HashKind::Md5, HashKind::Sha1, HashKind::Sha256, HashKind::Sha512];

    pub fn label(self) -> &'static str {
        match self {
            HashKind::Md5 => "MD5",
            HashKind::Sha1 => "SHA-1",
            HashKind::Sha256 => "SHA-256",
            HashKind::Sha512 => "SHA-512",
        }
    }

    fn algorithm(self) -> PCWSTR {
        match self {
            HashKind::Md5 => BCRYPT_MD5_ALGORITHM,
            HashKind::Sha1 => BCRYPT_SHA1_ALGORITHM,
            HashKind::Sha256 => BCRYPT_SHA256_ALGORITHM,
            HashKind::Sha512 => BCRYPT_SHA512_ALGORITHM,
        }
    }

    fn len(self) -> usize {
        match self {
            HashKind::Md5 => 16,
            HashKind::Sha1 => 20,
            HashKind::Sha256 => 32,
            HashKind::Sha512 => 64,
        }
    }

    /// Guesses the kind from the length of a pasted hex checksum.
    pub fn from_hex_len(len: usize) -> Option<HashKind> {
        HashKind::ALL.into_iter().find(|k| k.len() * 2 == len)
    }
}

struct Hasher {
    alg: BCRYPT_ALG_HANDLE,
    hash: BCRYPT_HASH_HANDLE,
    kind: HashKind,
}

impl Hasher {
    fn new(kind: HashKind) -> Result<Hasher> {
        let mut alg = BCRYPT_ALG_HANDLE::default();
        let mut hash = BCRYPT_HASH_HANDLE::default();
        unsafe {
            BCryptOpenAlgorithmProvider(&mut alg, kind.algorithm(), PCWSTR::null(), BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0))
                .ok()
                .map_err(|e| anyhow!("could not start {}: {e}", kind.label()))?;
            if let Err(e) = BCryptCreateHash(alg, &mut hash, None, None, 0).ok() {
                let _ = BCryptCloseAlgorithmProvider(alg, 0);
                bail!("could not start {}: {e}", kind.label());
            }
        }
        Ok(Hasher { alg, hash, kind })
    }

    fn update(&mut self, data: &[u8]) -> Result<()> {
        unsafe { BCryptHashData(self.hash, data, 0).ok().map_err(|e| anyhow!("hashing failed: {e}")) }
    }

    fn finish(self) -> Result<String> {
        let mut out = vec![0u8; self.kind.len()];
        unsafe { BCryptFinishHash(self.hash, &mut out, 0).ok().map_err(|e| anyhow!("hashing failed: {e}"))? };
        Ok(out.iter().map(|b| format!("{b:02x}")).collect())
    }
}

impl Drop for Hasher {
    fn drop(&mut self) {
        unsafe {
            let _ = BCryptDestroyHash(self.hash);
            let _ = BCryptCloseAlgorithmProvider(self.alg, 0);
        }
    }
}

pub fn hash_bytes(kind: HashKind, data: &[u8]) -> Result<String> {
    let mut h = Hasher::new(kind)?;
    h.update(data)?;
    h.finish()
}

/// Lowercase hex checksum of a file, read in 1 MB pieces.
pub fn hash_file(kind: HashKind, path: &Path) -> Result<String> {
    hash_file_while(kind, path, || true)
}

fn hash_file_while(kind: HashKind, path: &Path, active: impl Fn() -> bool) -> Result<String> {
    if !active() {
        bail!("Checksum check stopped.");
    }
    let mut file = File::open(path).map_err(|e| anyhow!("Could not read the file. {e}"))?;
    let mut h = Hasher::new(kind)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if !active() {
            bail!("Checksum check stopped.");
        }
        let n = file.read(&mut buf).map_err(|e| anyhow!("Could not read the file. {e}"))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n])?;
    }
    h.finish()
}

/// Accept a single digest, optionally labelled. Never discard arbitrary text
/// or infer a different algorithm from the length when a label was supplied.
fn digest_text(expected: &str) -> Result<String> {
    let lower = expected.trim().to_ascii_lowercase();
    let mut text = lower.as_str();
    let mut label = None;
    for kind in HashKind::ALL {
        let name = kind.label().to_ascii_lowercase();
        if let Some(rest) = text.strip_prefix(&name).or_else(|| text.strip_prefix(&name.replace('-', ""))) {
            if !rest.starts_with([':', '=', ' ', '\t']) {
                bail!("Invalid checksum. Put a space, colon or equals sign after the label.");
            }
            let rest = rest.trim_start_matches([' ', '\t']);
            text = rest.strip_prefix([':', '=']).unwrap_or(rest).trim_start_matches([' ', '\t']);
            label = Some(kind);
            break;
        }
    }

    let mut hex = String::new();
    for group in text.split(':') {
        let group = group.trim_matches([' ', '\t']);
        if group.is_empty() {
            bail!("Invalid checksum. Paste a single hexadecimal value.");
        }
        for part in group.split([' ', '\t']).filter(|part| !part.is_empty()) {
            if part.len() % 2 != 0 || hex.len() + part.len() > 128 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                bail!("Invalid checksum. Use hexadecimal byte pairs separated only by spaces or colons.");
            }
            hex.push_str(part);
        }
    }
    if let Some(kind) = label
        && HashKind::from_hex_len(hex.len()).is_some_and(|actual| actual != kind)
    {
        bail!("Invalid checksum. {} needs {} hexadecimal digits.", kind.label(), kind.len() * 2);
    }
    Ok(hex)
}

/// The comparison dialog also calls this while a value is still being typed.
pub fn normalize(expected: &str) -> String {
    digest_text(expected).unwrap_or_default()
}

pub(crate) fn parse(expected: &str) -> Result<(HashKind, String)> {
    let hex = digest_text(expected)?;
    let kind = HashKind::from_hex_len(hex.len())
        .context("Invalid checksum. Paste an MD5, SHA-1, SHA-256 or SHA-512 value.")?;
    Ok((kind, hex))
}

/// Hashes the file and compares it with a pasted or service-provided digest.
/// The error says what went wrong in plain words.
pub fn verify_file(path: &Path, expected: &str) -> Result<()> {
    verify_file_while(path, expected, || true)
}

pub(crate) fn verify_file_while(path: &Path, expected: &str, active: impl Fn() -> bool) -> Result<()> {
    let (kind, hex) = parse(expected)?;
    let actual = hash_file_while(kind, path, active)?;
    if actual == hex {
        Ok(())
    } else {
        bail!("The {} checksum does not match. The file may be damaged or changed.", kind.label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests() {
        assert_eq!(hash_bytes(HashKind::Md5, b"abc").unwrap(), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hash_bytes(HashKind::Sha1, b"abc").unwrap(), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hash_bytes(HashKind::Sha256, b"abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert!(hash_bytes(HashKind::Sha512, b"abc").unwrap().starts_with("ddaf35a193617aba"));
    }

    #[test]
    fn file_matches_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        assert_eq!(hash_file(HashKind::Sha256, &path).unwrap(), hash_bytes(HashKind::Sha256, &data).unwrap());
    }

    #[test]
    fn normalizes_pasted_text() {
        assert_eq!(normalize(" sha256:AB CD "), "abcd");
        assert_eq!(normalize("AB:CD:EF"), "abcdef");
        assert_eq!(normalize("MD5 = 00ff"), "00ff");
        assert_eq!(HashKind::from_hex_len(64), Some(HashKind::Sha256));
        assert_eq!(HashKind::from_hex_len(10), None);
    }

    #[test]
    fn completion_accepts_only_unambiguous_digests() {
        for kind in HashKind::ALL {
            let hex = hash_bytes(kind, b"abc").unwrap();
            let pairs = hex.as_bytes().chunks(2).map(|b| std::str::from_utf8(b).unwrap()).collect::<Vec<_>>().join(":");
            for value in [hex.clone(), format!(" {} = {} ", kind.label(), pairs.to_uppercase()), format!("{}:{}", kind.label().replace('-', ""), hex)] {
                assert_eq!(parse(&value).unwrap(), (kind, hex.clone()));
            }
        }
        let md5 = "900150983cd24fb0d6963f7d28e17f72";
        for bad in [
            "", " ", "abc", "sha256", "00:11", &format!("sha256:{md5}"), &format!("sha-512 {md5}"),
            &format!("MD5{md5}"), &format!("{md5}!!"), &format!("md5::{md5}"), &format!("zz{md5}"),
            &format!("{md5}:"), &format!("{md5}\n{md5}"), &format!("{}!{}", &md5[..8], &md5[8..]),
        ] {
            assert!(parse(bad).is_err(), "accepted {bad:?}");
            assert_ne!(normalize(bad), md5);
        }
    }
}

//! Integrity engine: streaming content hashes.
//!
//! BLAKE3 is the default (fast, parallelisable, 256-bit). SHA-256 is offered
//! for interoperability with external tools (`sha256sum`, manifests consumed
//! by other systems).

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum HashAlgo {
    #[default]
    Blake3,
    Sha256,
}

impl fmt::Display for HashAlgo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HashAlgo::Blake3 => "blake3",
            HashAlgo::Sha256 => "sha256",
        })
    }
}

impl FromStr for HashAlgo {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "blake3" => Ok(HashAlgo::Blake3),
            "sha256" | "sha-256" => Ok(HashAlgo::Sha256),
            _ => Err(format!(
                "unknown hash algorithm '{s}' (expected blake3 or sha256)"
            )),
        }
    }
}

/// Verification level of a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VerifyLevel {
    /// Sizes and I/O results only.
    Fast,
    /// Hash source while streaming, re-read and hash destination.
    #[default]
    Verified,
    /// Verified + metadata re-read and compared + fsync of files and directories.
    Strict,
}

impl FromStr for VerifyLevel {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "fast" | "none" => Ok(Self::Fast),
            "verified" => Ok(Self::Verified),
            "strict" => Ok(Self::Strict),
            _ => Err(format!("unknown verify level '{s}' (fast|verified|strict)")),
        }
    }
}

pub enum Hasher {
    Blake3(Box<blake3::Hasher>),
    Sha256(sha2::Sha256),
}

impl Hasher {
    pub fn new(algo: HashAlgo) -> Self {
        match algo {
            HashAlgo::Blake3 => Hasher::Blake3(Box::new(blake3::Hasher::new())),
            HashAlgo::Sha256 => {
                use sha2::Digest;
                Hasher::Sha256(sha2::Sha256::new())
            }
        }
    }
    pub fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Blake3(h) => {
                h.update(data);
            }
            Hasher::Sha256(h) => {
                use sha2::Digest;
                h.update(data);
            }
        }
    }
    pub fn finalize_hex(self) -> String {
        match self {
            Hasher::Blake3(h) => h.finalize().to_hex().to_string(),
            Hasher::Sha256(h) => {
                use sha2::Digest;
                h.finalize().iter().map(|b| format!("{b:02x}")).collect()
            }
        }
    }
}

/// Hash everything readable from `r`.
pub fn hash_reader(algo: HashAlgo, r: &mut dyn std::io::Read) -> std::io::Result<(String, u64)> {
    let mut h = Hasher::new(algo);
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        h.update(&buf[..n]);
        total += n as u64;
    }
    Ok((h.finalize_hex(), total))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_vectors() {
        let mut h = Hasher::new(HashAlgo::Sha256);
        h.update(b"abc");
        assert_eq!(
            h.finalize_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let mut h = Hasher::new(HashAlgo::Blake3);
        h.update(b"");
        assert_eq!(
            h.finalize_hex(),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
    }
}

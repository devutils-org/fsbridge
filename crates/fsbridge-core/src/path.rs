//! Validated virtual paths inside a volume.

use crate::{FsError, FsName, Result};
use std::fmt;

/// An absolute path inside a volume, as a list of components.
///
/// Parsing collapses `.` and empty components and **rejects** `..`: paths
/// coming from the command line or a manifest can never escape the volume
/// root, and symlink targets are resolved by the backend-agnostic resolver
/// in [`crate::ReaderExt`] which clamps at the root.
#[derive(Clone, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub struct VPath(Vec<FsName>);

impl VPath {
    pub fn root() -> Self {
        Self(Vec::new())
    }
    pub fn parse(s: &str) -> Result<Self> {
        Self::parse_bytes(s.as_bytes())
    }
    pub fn parse_bytes(s: &[u8]) -> Result<Self> {
        let mut comps = Vec::new();
        for c in s.split(|&b| b == b'/') {
            match c {
                b"" | b"." => {}
                b".." => {
                    return Err(FsError::InvalidPath(format!(
                        "'..' is not allowed in volume paths: {}",
                        String::from_utf8_lossy(s)
                    )))
                }
                _ => comps.push(FsName::new(c).ok_or_else(|| {
                    FsError::InvalidPath(String::from_utf8_lossy(s).into_owned())
                })?),
            }
        }
        Ok(Self(comps))
    }
    pub fn components(&self) -> &[FsName] {
        &self.0
    }
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }
    pub fn join(&self, name: &FsName) -> Self {
        let mut v = self.0.clone();
        v.push(name.clone());
        Self(v)
    }
    pub fn parent(&self) -> Option<Self> {
        if self.0.is_empty() {
            None
        } else {
            Some(Self(self.0[..self.0.len() - 1].to_vec()))
        }
    }
    pub fn file_name(&self) -> Option<&FsName> {
        self.0.last()
    }
    pub fn depth(&self) -> usize {
        self.0.len()
    }
    pub fn strip_prefix(&self, prefix: &VPath) -> Option<VPath> {
        self.0
            .strip_prefix(prefix.0.as_slice())
            .map(|r| VPath(r.to_vec()))
    }
    pub fn from_components(c: Vec<FsName>) -> Self {
        Self(c)
    }
    pub fn to_bytes(&self) -> Vec<u8> {
        if self.0.is_empty() {
            return b"/".to_vec();
        }
        let mut v = Vec::new();
        for c in &self.0 {
            v.push(b'/');
            v.extend_from_slice(c.as_bytes());
        }
        v
    }
}

impl fmt::Display for VPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.to_bytes()))
    }
}
impl fmt::Debug for VPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "VPath({self})")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse() {
        assert_eq!(VPath::parse("/a//b/./c/").unwrap().to_string(), "/a/b/c");
        assert!(VPath::parse("/a/../b").is_err());
        assert!(VPath::parse("").unwrap().is_root());
    }
}

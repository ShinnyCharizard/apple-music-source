//! Pinned inventory of Apple's Android FairPlay libraries downloaded on demand.
//!
//! These 22 libraries are never bundled in this repository or its release packages.
//! Every download validates exact domain, HTTPS scheme, exact byte size, and SHA-256.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use url::Url;

pub const EXPECTED_LIBRARY_COUNT: usize = 22;
pub const MAX_LIBRARY_BYTES: u64 = 32 * 1024 * 1024;
pub const EMBEDDED_MANIFEST_JSON: &str = include_str!("../../runtime/fairplay-manifest.json");

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FairPlayFile {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FairPlayManifest {
    pub version: u32,
    pub sources: Vec<String>,
    pub stubs: Vec<String>,
    pub files: Vec<FairPlayFile>,
}

impl FairPlayManifest {
    /// Parses and strictly validates the embedded pinned manifest.
    pub fn load_embedded() -> Result<Self, String> {
        Self::parse_and_validate(EMBEDDED_MANIFEST_JSON)
    }

    pub fn parse_and_validate(raw: &str) -> Result<Self, String> {
        let manifest: Self =
            serde_json::from_str(raw).map_err(|e| format!("invalid FairPlay manifest JSON: {e}"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!("unsupported FairPlay manifest version {}", self.version));
        }
        if self.sources.is_empty() {
            return Err("FairPlay manifest has no download sources".into());
        }
        for source in &self.sources {
            let parsed = Url::parse(source)
                .map_err(|e| format!("invalid FairPlay source URL {source}: {e}"))?;
            if parsed.scheme() != "https"
                || parsed.host_str() != Some("raw.githubusercontent.com")
                || !parsed.path().ends_with("/rootfs/system/lib64")
            {
                return Err(format!("untrusted FairPlay source URL: {source}"));
            }
        }
        if self.stubs.len() != 3 {
            return Err(format!("expected 3 companion stubs, got {}", self.stubs.len()));
        }
        for stub in &self.stubs {
            validate_so_filename(stub)?;
        }
        if self.files.len() != EXPECTED_LIBRARY_COUNT {
            return Err(format!(
                "expected {EXPECTED_LIBRARY_COUNT} FairPlay libraries, got {}",
                self.files.len()
            ));
        }
        let mut seen = HashSet::with_capacity(self.files.len());
        for entry in &self.files {
            validate_so_filename(&entry.name)?;
            if !seen.insert(entry.name.as_str()) {
                return Err(format!("duplicate FairPlay entry: {}", entry.name));
            }
            if entry.size == 0 || entry.size > MAX_LIBRARY_BYTES {
                return Err(format!("invalid byte size for {}", entry.name));
            }
            if entry.sha256.len() != 64
                || !entry
                    .sha256
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(format!("invalid SHA-256 hex digest for {}", entry.name));
            }
        }
        Ok(())
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

fn validate_so_filename(name: &str) -> Result<(), String> {
    if name.is_empty()
        || Path::new(name).file_name().and_then(|s| s.to_str()) != Some(name)
        || !name.ends_with(".so")
        || name.contains(['/', '\\', '\0'])
    {
        return Err(format!("invalid shared library filename: {name}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_manifest_is_valid_and_complete() {
        let m = FairPlayManifest::load_embedded().unwrap();
        assert_eq!(m.files.len(), 22);
        assert_eq!(m.sources.len(), 2);
        assert_eq!(m.stubs, vec!["libandroid.so", "libOpenSLES.so", "libdl.so"]);
        assert!(m.total_bytes() > 60_000_000);
    }

    #[test]
    fn rejects_non_github_raw_source() {
        let mut m = FairPlayManifest::load_embedded().unwrap();
        m.sources[0] = "https://example.com/rootfs/system/lib64".into();
        assert!(m.validate().is_err());
    }

    #[test]
    fn rejects_path_traversal_filename() {
        let mut m = FairPlayManifest::load_embedded().unwrap();
        m.files[0].name = "../evil.so".into();
        assert!(m.validate().is_err());
    }
}

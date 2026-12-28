//! Calibration follows the physical drive across changes of mount point and firmware.

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{
    SCHEMA_VERSION, atomic_json, check_dir, invalid_data, read_json, sync_dir, validate_id,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct DriveKey(String);

impl DriveKey {
    pub(crate) fn new(
        stable_id: Option<&str>,
        vendor: &str,
        product: &str,
        serial: Option<&str>,
    ) -> Self {
        let mut hash = blake3::Hasher::new();
        let label = if let Some(id) = stable_id.map(str::trim).filter(|s| !s.is_empty()) {
            hash.update(b"id:").update(id.as_bytes());
            id.to_ascii_lowercase()
        } else {
            let normalize = |s: &str| {
                s.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase()
            };
            let vendor = normalize(vendor);
            let product = normalize(product);
            let serial = normalize(serial.unwrap_or_default());
            hash.update(b"model:");
            for part in [&vendor, &product, &serial] {
                hash.update(&(part.len() as u64).to_le_bytes())
                    .update(part.as_bytes());
            }
            format!("{vendor}-{product}")
        };
        let slug: String = label
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-")
            .chars()
            .take(47)
            .collect();
        let slug = slug.trim_end_matches('-');
        let slug = if slug.is_empty() { "drive" } else { slug };
        let suffix: String = hash.finalize().to_hex().chars().take(16).collect();
        Self(format!("{slug}-{suffix}"))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    pub(crate) fn parse(raw: &str) -> io::Result<Self> {
        let key = Self(raw.to_owned());
        key.validate()?;
        Ok(key)
    }

    fn validate(&self) -> io::Result<()> {
        validate_id(&self.0)?;
        let valid_suffix = self.0.rsplit_once('-').is_some_and(|(slug, suffix)| {
            !slug.is_empty() && suffix.len() == 16 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
        });
        if !valid_suffix || self.0.len() > 64 || self.0.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(invalid_data("invalid drive key"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeyDiscProof {
    pub(crate) disc_id: String,
    pub(crate) measured_offset: i32,
    pub(crate) confidence: u32,
    pub(crate) verified_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum C2Mode {
    Auto,
    ForceOn,
    ForceOff,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DriveOverrides {
    pub(crate) read_offset: Option<i32>,
    pub(crate) c2_mode: Option<C2Mode>,
    pub(crate) defeat_cache: Option<bool>,
    pub(crate) overread_lead_in: Option<bool>,
    pub(crate) overread_lead_out: Option<bool>,
    pub(crate) speed_limit: Option<u32>,
    pub(crate) gap_handling: Option<String>,
    pub(crate) rip_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DriveProfile {
    pub(crate) schema_version: u32,
    pub(crate) drive_key: DriveKey,
    pub(crate) vendor: String,
    pub(crate) product: String,
    pub(crate) revision: String,
    pub(crate) serial: Option<String>,
    pub(crate) stable_id: Option<String>,
    pub(crate) measured_offset: Option<i32>,
    pub(crate) offset_source: Option<String>,
    pub(crate) offset_confidence: Option<u32>,
    pub(crate) key_discs: Vec<KeyDiscProof>,
    pub(crate) cache_sectors: Option<u32>,
    pub(crate) accurate_stream: Option<bool>,
    pub(crate) c2_supported: Option<bool>,
    pub(crate) c2_empirically_verified: Option<bool>,
    pub(crate) overread_lead_in: Option<bool>,
    pub(crate) overread_lead_out: Option<bool>,
    pub(crate) max_speed: Option<u32>,
    pub(crate) overrides: DriveOverrides,
    pub(crate) updated_at: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ProfileStore(pub(super) PathBuf);

impl ProfileStore {
    fn path(&self, key: &DriveKey) -> io::Result<PathBuf> {
        key.validate()?;
        Ok(self.0.join(format!("{}.json", key.as_str())))
    }

    pub(crate) fn load(&self, key: &DriveKey) -> io::Result<DriveProfile> {
        let profile: DriveProfile = read_json(&self.path(key)?)?;
        if profile.schema_version != SCHEMA_VERSION || profile.drive_key != *key {
            return Err(invalid_data("unsupported or mismatched drive profile"));
        }
        Ok(profile)
    }

    pub(crate) fn save(&self, profile: &DriveProfile) -> io::Result<()> {
        if profile.schema_version != SCHEMA_VERSION {
            return Err(invalid_data("unsupported drive profile"));
        }
        super::ensure_store_ready(super::parent(&self.0)?)?;
        atomic_json(&self.path(&profile.drive_key)?, profile)
    }

    /// Writes and fsyncs a profile to a temporary file inside `profiles/`
    /// before committing its receipt, failing early on permission/ENOSPC
    /// errors with zero side effects.
    pub(crate) fn stage_save(&self, profile: &DriveProfile) -> io::Result<NamedTempFile> {
        if profile.schema_version != SCHEMA_VERSION {
            return Err(invalid_data("unsupported drive profile"));
        }
        let _ = self.path(&profile.drive_key)?;
        super::ensure_store_ready(super::parent(&self.0)?)?;
        check_dir(&self.0)?;
        let mut temp = NamedTempFile::new_in(&self.0)?;
        {
            let mut buf = io::BufWriter::new(temp.as_file_mut());
            serde_json::to_writer(&mut buf, profile)?;
            buf.flush()?;
        }
        temp.as_file().sync_all()?;
        Ok(temp)
    }

    /// Atomically persists a previously staged profile temp file and syncs the
    /// directory.
    pub(crate) fn commit_staged(&self, key: &DriveKey, staged: NamedTempFile) -> io::Result<()> {
        let path = self.path(key)?;
        check_dir(&self.0)?;
        staged.persist(path).map_err(|e| e.error)?;
        sync_dir(&self.0)
    }

    /// Verifies `profiles/` is writable before committing a delete receipt
    /// when the target profile currently exists.
    pub(crate) fn check_writable_for_delete(&self, key: &DriveKey) -> io::Result<()> {
        let path = self.path(key)?;
        match check_dir(&self.0) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
        if path.exists() {
            let probe = NamedTempFile::new_in(&self.0)?;
            drop(probe);
        }
        Ok(())
    }

    pub(crate) fn list(&self) -> io::Result<Vec<DriveProfile>> {
        self.scan(false)
    }

    pub(crate) fn reconcile_on_startup(&self) -> io::Result<()> {
        self.scan(true).map(|_| ())
    }

    fn scan(&self, quarantine_corrupt: bool) -> io::Result<Vec<DriveProfile>> {
        match check_dir(&self.0) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
        let mut profiles = Vec::new();
        for entry in fs::read_dir(&self.0)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(key) = name.to_str().and_then(|s| s.strip_suffix(".json")) else {
                continue;
            };
            match self.load(&DriveKey(key.to_owned())) {
                Ok(profile) => profiles.push(profile),
                Err(error)
                    if quarantine_corrupt
                        && matches!(
                            error.kind(),
                            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                        )
                        && entry.file_type()?.is_file() =>
                {
                    tracing::warn!(%error, %key, "quarantining corrupt drive profile");
                    super::quarantine(&entry.path(), "profile")?;
                }
                Err(error) => tracing::warn!(%error, %key, "skipping unreadable drive profile"),
            }
        }
        profiles.sort_by(|a, b| a.drive_key.as_str().cmp(b.drive_key.as_str()));
        Ok(profiles)
    }

    #[cfg(test)]
    pub(crate) fn reset_overrides(&self, key: &DriveKey, now: &str) -> io::Result<()> {
        let mut profile = self.load(key)?;
        profile.overrides = DriveOverrides::default();
        profile.updated_at = now.to_owned();
        self.save(&profile)
    }

    pub(crate) fn delete(&self, key: &DriveKey) -> io::Result<()> {
        check_dir(&self.0)?;
        fs::remove_file(self.path(key)?)?;
        sync_dir(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discs_store::DiscsStore;

    fn profile() -> DriveProfile {
        DriveProfile {
            schema_version: 1,
            drive_key: DriveKey::new(None, "ACME", "Blue", Some("ZX1")),
            vendor: "ACME".into(),
            product: "Blue".into(),
            revision: "1".into(),
            serial: Some("ZX1".into()),
            stable_id: None,
            measured_offset: Some(-12),
            offset_source: Some("key_disc".into()),
            offset_confidence: Some(10),
            key_discs: vec![KeyDiscProof {
                disc_id: "disc".into(),
                measured_offset: -12,
                confidence: 10,
                verified_at: "today".into(),
            }],
            cache_sectors: Some(512),
            accurate_stream: Some(true),
            c2_supported: Some(true),
            c2_empirically_verified: None,
            overread_lead_in: None,
            overread_lead_out: Some(false),
            max_speed: Some(40),
            overrides: DriveOverrides {
                c2_mode: Some(C2Mode::ForceOff),
                read_offset: Some(2),
                ..DriveOverrides::default()
            },
            updated_at: "today".into(),
        }
    }

    #[test]
    fn identity_survives_model_spelling() {
        let key = |id, product, serial| DriveKey::new(id, " ACME ", product, Some(serial));
        assert_eq!(key(None, "Blue", "ZX1"), profile().drive_key);
        assert_eq!(
            key(None, "BLUE    ray", "zx1"),
            key(Some(" "), "blue ray", "ZX1")
        );
        assert_ne!(key(None, "Blue", "ZX1"), key(None, "Blue", "ZX2"));
        assert_eq!(key(Some("1"), "Blue", "a"), key(Some("1"), "Green", "b"));
        let long = "../A:B /♩".repeat(100);
        let key = DriveKey::new(Some(&long), "", "", None);
        key.validate().unwrap();
        assert_eq!(key.as_str().len(), 64);
        assert_eq!(key.as_str().rsplit_once('-').unwrap().1.len(), 16);
        let label = format!("{} model", "a".repeat(46));
        let key = DriveKey::new(Some(&label), "", "", None);
        assert!(!key.as_str().contains("--"));
    }

    #[test]
    fn reset_keeps_calibration() {
        let temp = tempfile::tempdir().unwrap();
        let store = DiscsStore::new(temp.path()).unwrap().profiles();
        let mut p = profile();
        store.save(&p).unwrap();
        assert_eq!(store.load(&p.drive_key).unwrap(), p);
        store.reset_overrides(&p.drive_key, "tomorrow").unwrap();
        p.overrides = DriveOverrides::default();
        p.updated_at = "tomorrow".into();
        assert_eq!(store.load(&p.drive_key).unwrap(), p);
        store.delete(&p.drive_key).unwrap();
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn corrupt_profiles_are_isolated() {
        let temp = tempfile::tempdir().unwrap();
        let store = DiscsStore::new(temp.path()).unwrap().profiles();
        let mut p = profile();
        store.save(&p).unwrap();
        let bad = DriveKey::new(Some("bad"), "", "", None);
        let path = store.path(&bad).unwrap();
        fs::write(&path, "{").unwrap();
        assert_eq!(store.list().unwrap(), [p.clone()]);
        store.reconcile_on_startup().unwrap();
        assert!(!path.exists());
        let quarantine = temp.path().join("discs/quarantine");
        let saved = quarantine.join(format!("{}-profile", bad.as_str()));
        assert_eq!(fs::read_to_string(&saved).unwrap(), "{");
        atomic_json(&path, &p).unwrap();
        assert!(store.load(&bad).is_err());
        p.drive_key = bad.clone();
        p.schema_version = 2;
        assert!(store.save(&p).is_err());
        atomic_json(&path, &p).unwrap();
        assert!(store.load(&bad).is_err());
        assert_eq!(store.list().unwrap(), [profile()]);
        store.reconcile_on_startup().unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(saved).unwrap(), "{");
        assert_eq!(fs::read_dir(quarantine).unwrap().count(), 2);
        assert_eq!(store.list().unwrap(), [profile()]);
        assert!(store.delete(&DriveKey("../outside".into())).is_err());
    }
}

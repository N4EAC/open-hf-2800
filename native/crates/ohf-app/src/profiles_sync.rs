//! Curated bandplan profile catalog sync from GitHub raw (`main` branch) and local storage helpers.
//!
//! Each downloaded `.toml` is checked against the SHA-256 listed in `profiles/manifest.json`
//! fetched from the same `NT7S/open-hf-2800` `main` branch over HTTPS. That guards against
//! corrupted or truncated downloads and ensures every file passes schema validation before
//! installation; source authenticity relies on GitHub HTTPS transport and repository write
//! controls rather than an offline detached signature.

use std::path::PathBuf;

use directories::ProjectDirs;
use ohf_proto::{
    is_safe_profile_filename, is_valid_profile_id, parse_and_validate_toml, ProfileManifest,
    ProfileRegistry, ProfileSource, BANDPLAN_SCHEMA_VERSION,
};
use sha2::{Digest, Sha256};

use crate::updater::curl_get_bytes_plain;

/// Pinned raw GitHub URL prefix for verified profiles in `NT7S/open-hf-2800`.
pub const PROFILES_RAW_BASE_URL: &str =
    "https://raw.githubusercontent.com/NT7S/open-hf-2800/main/profiles/";
pub const PROFILES_MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/NT7S/open-hf-2800/main/profiles/manifest.json";

/// UI status for the verified profile catalog refresh flow.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProfileSyncState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        checked_count: usize,
    },
    Updated {
        installed: Vec<String>,
        unchanged: usize,
    },
    Error(String),
}

impl ProfileSyncState {
    pub fn summary(&self) -> String {
        match self {
            Self::Idle => String::new(),
            Self::Checking => "Checking verified profile catalog…".into(),
            Self::UpToDate { checked_count } => {
                format!("All {checked_count} verified profiles are up to date.")
            }
            Self::Updated {
                installed,
                unchanged,
            } => format!(
                "Installed/updated {} verified profile(s): {} ({unchanged} unchanged).",
                installed.len(),
                installed.join(", ")
            ),
            Self::Error(e) => format!("Profile sync failed: {e}"),
        }
    }
}

/// Default writable profiles root directory (`<data_local_dir>/profiles`).
pub fn default_profiles_dir() -> PathBuf {
    ProjectDirs::from("org", "open-hf-2800", "open-hf-2800")
        .map(|p| p.data_local_dir().join("profiles"))
        .unwrap_or_else(|| PathBuf::from("profiles"))
}

pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn verify_sha256_hex(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    if !is_valid_sha256_hex(expected_hex) {
        return Err(format!("invalid expected sha256 hash: {expected_hex:?}"));
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(expected_hex) {
        return Err(format!(
            "SHA-256 mismatch (expected {expected_hex}, got {actual})"
        ));
    }
    Ok(())
}

/// Parse and structurally validate `profiles/manifest.json`.
pub fn parse_and_verify_manifest(raw: &[u8]) -> Result<ProfileManifest, String> {
    let manifest: ProfileManifest =
        serde_json::from_slice(raw).map_err(|e| format!("invalid manifest JSON: {e}"))?;
    if manifest.schema_version != BANDPLAN_SCHEMA_VERSION {
        return Err(format!(
            "unsupported manifest schema_version {} (expected {})",
            manifest.schema_version, BANDPLAN_SCHEMA_VERSION
        ));
    }
    for entry in &manifest.profiles {
        if !is_valid_profile_id(&entry.id) {
            return Err(format!("invalid profile id in manifest: {:?}", entry.id));
        }
        if !is_safe_profile_filename(&entry.file) {
            return Err(format!(
                "unsafe profile filename in manifest for {}: {:?}",
                entry.id, entry.file
            ));
        }
        if !is_valid_sha256_hex(&entry.sha256) {
            return Err(format!(
                "invalid sha256 in manifest for {}: {:?}",
                entry.id, entry.sha256
            ));
        }
    }
    Ok(manifest)
}

/// Fetch `manifest.json` and download any new or updated verified profiles via `fetch`,
/// verifying SHA-256 and full bandplan validation before atomic installation into `verified/`.
///
/// Returns `(installed_ids, unchanged_count)`.
pub fn sync_verified_profiles_with_fetcher<F>(
    reg: &mut ProfileRegistry,
    mut fetch: F,
) -> Result<(Vec<String>, usize), String>
where
    F: FnMut(&str) -> Result<Vec<u8>, String>,
{
    let manifest_bytes = fetch(PROFILES_MANIFEST_URL)?;
    let manifest = parse_and_verify_manifest(&manifest_bytes)?;

    let mut installed = Vec::new();
    let mut unchanged = 0usize;

    for entry in &manifest.profiles {
        // Check whether built-in or already-installed verified copy is already at this revision or newer.
        let already_current = reg.get(&entry.id).is_some_and(|existing| {
            matches!(
                existing.source,
                ProfileSource::BuiltIn | ProfileSource::Verified
            ) && !entry.revision.is_empty()
                && existing.profile.revision >= entry.revision
        });
        if already_current {
            unchanged += 1;
            continue;
        }
        // Also check the verified file on disk directly if a Custom override shadows it.
        if let Some(vdir) = reg.verified_dir() {
            let vpath = vdir.join(format!("{}.toml", entry.id));
            if let Ok(existing_bytes) = std::fs::read(&vpath) {
                if sha256_hex(&existing_bytes).eq_ignore_ascii_case(&entry.sha256) {
                    unchanged += 1;
                    continue;
                }
            }
        }

        let url = format!("{PROFILES_RAW_BASE_URL}{}", entry.file);
        let bytes = fetch(&url)?;
        verify_sha256_hex(&bytes, &entry.sha256)
            .map_err(|e| format!("{}: {e}", entry.file))?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| format!("{}: not valid UTF-8: {e}", entry.file))?;
        let parsed =
            parse_and_validate_toml(text).map_err(|e| format!("{}: {e}", entry.file))?;
        if parsed.id != entry.id {
            return Err(format!(
                "{}: manifest id {:?} does not match file id {:?}",
                entry.file, entry.id, parsed.id
            ));
        }
        reg.save_verified_toml(&entry.id, text)
            .map_err(|e| format!("{}: failed to save: {e}", entry.file))?;
        installed.push(entry.id.clone());
    }

    Ok((installed, unchanged))
}

/// Sync verified profiles from the pinned GitHub repository using OS `curl`.
pub fn sync_verified_profiles_online(
    reg: &mut ProfileRegistry,
) -> Result<(Vec<String>, usize), String> {
    sync_verified_profiles_with_fetcher(reg, |url| {
        if !url.starts_with(PROFILES_RAW_BASE_URL) {
            return Err(format!("refusing to fetch untrusted URL: {url}"));
        }
        curl_get_bytes_plain(url, 15)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::builtin_profile;
    use std::collections::HashMap;
    use std::fs;

    #[test]
    fn sync_installs_verified_profile_and_rejects_bad_hash_or_traversal() {
        let tmp = std::env::temp_dir().join(format!(
            "ohf_profile_sync_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        let mut reg = ProfileRegistry::load_from_dir(&tmp);

        // Build a synthetic new verified country profile (de-darc)
        let mut de = builtin_profile("iaru-r1").unwrap();
        de.id = "de-darc".into();
        de.name = "Germany (BNetzA / DARC)".into();
        de.revision = "2026-12-20".into();
        let de_toml = de.to_toml_pretty().unwrap();
        let de_hash = sha256_hex(de_toml.as_bytes());

        let manifest = serde_json::json!({
            "schema_version": 1,
            "updated_utc": "2026-12-20T00:00:00Z",
            "profiles": [
                {
                    "id": "de-darc",
                    "name": "Germany (BNetzA / DARC)",
                    "iaru_region": 1,
                    "revision": "2026-12-20",
                    "effective_date": "2026-01-01",
                    "file": "de-darc.toml",
                    "sha256": de_hash,
                    "summary": "Germany HF bandplan"
                }
            ]
        })
        .to_string();

        let mut mock: HashMap<String, Vec<u8>> = HashMap::new();
        mock.insert(PROFILES_MANIFEST_URL.to_owned(), manifest.into_bytes());
        mock.insert(
            format!("{PROFILES_RAW_BASE_URL}de-darc.toml"),
            de_toml.as_bytes().to_vec(),
        );

        let (installed, unchanged) =
            sync_verified_profiles_with_fetcher(&mut reg, |u| {
                mock.get(u).cloned().ok_or_else(|| format!("404 {u}"))
            })
            .expect("sync should succeed");
        assert_eq!(installed, vec!["de-darc".to_owned()]);
        assert_eq!(unchanged, 0);
        let entry = reg.get("de-darc").expect("de-darc installed");
        assert_eq!(entry.source, ProfileSource::Verified);

        // Second sync is a no-op (unchanged=1)
        let (inst2, unch2) = sync_verified_profiles_with_fetcher(&mut reg, |u| {
            mock.get(u).cloned().ok_or_else(|| format!("404 {u}"))
        })
        .unwrap();
        assert!(inst2.is_empty());
        assert_eq!(unch2, 1);

        // Tampered bytes must fail SHA-256 check
        let mut tampered = de.clone();
        tampered.id = "fr-ref".into();
        let fr_toml = tampered.to_toml_pretty().unwrap();
        let bad_manifest = serde_json::json!({
            "schema_version": 1,
            "profiles": [{
                "id": "fr-ref",
                "name": "France",
                "iaru_region": 1,
                "revision": "2026-12-20",
                "file": "fr-ref.toml",
                "sha256": "0".repeat(64)
            }]
        })
        .to_string();
        let err = sync_verified_profiles_with_fetcher(&mut reg, |u| {
            if u == PROFILES_MANIFEST_URL {
                Ok(bad_manifest.as_bytes().to_vec())
            } else {
                Ok(fr_toml.as_bytes().to_vec())
            }
        })
        .unwrap_err();
        assert!(err.contains("SHA-256 mismatch"), "unexpected err: {err}");
        assert!(reg.get("fr-ref").is_none());

        // Path traversal filename in manifest must be rejected
        let evil_manifest = serde_json::json!({
            "schema_version": 1,
            "profiles": [{
                "id": "evil",
                "name": "Evil",
                "iaru_region": 1,
                "revision": "2026-12-20",
                "file": "../evil.toml",
                "sha256": "a".repeat(64)
            }]
        })
        .to_string();
        assert!(parse_and_verify_manifest(evil_manifest.as_bytes()).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }
}

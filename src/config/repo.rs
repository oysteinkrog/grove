use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use crate::config::global::LaunchOverride;

pub const MAX_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum RepoConfigError {
    #[error(
        ".grove/config.json has schema_version {found} but this build only understands up to {max}.\nUpgrade grove or downgrade the config."
    )]
    SchemaTooNew { found: u32, max: u32 },
    #[error("failed to read .grove/config.json: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse .grove/config.json: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PerRepoConfig {
    pub schema_version: u32,
    #[serde(default)]
    pub launch: Option<LaunchOverride>,
    #[serde(default)]
    pub default_base: Option<String>,
    /// Build folders, relative to a lane, that are nested btrfs subvolumes
    /// in snapshot lanes, so `grove snap` leaves their contents out. For the
    /// desktop repo: `rust/target`, `src/motioncatalyst/BUILD`, `artifacts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_subvolumes: Vec<String>,
    /// Settings for `grove snap`.
    #[serde(default, skip_serializing_if = "SnapConfig::is_default")]
    pub snap: SnapConfig,
}

/// Settings for `grove snap`. Every field is optional; see the getters for
/// the defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapConfig {
    /// Hours for which the newest snap per hour is kept (default 6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_hourly: Option<u32>,
    /// Days for which the newest snap per day is kept (default 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_daily: Option<u32>,
    /// Below this much "Free (estimated)" data space, in GiB, no new snaps
    /// are taken of lanes whose snap would hold build output (default 120).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_below_gib: Option<u64>,
    /// Below this much free data space, in GiB, no snaps at all are taken,
    /// not even of lanes whose build folders are subvolumes (default 20).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_below_gib: Option<u64>,
    /// Below this much free data space, in GiB, old snaps are thinned until
    /// free space is back above it (default 80).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thin_below_gib: Option<u64>,
    /// Snaps deleted per thinning batch (default 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thin_batch: Option<usize>,
    /// Seconds to wait after each batch before free space is read again
    /// (default 30): the btrfs cleaner frees the space after the delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thin_pause_secs: Option<u64>,
    /// Most batches in one run (default 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thin_max_batches: Option<usize>,
    /// Hours a lane's snap waits while its `.grove-trash` holds old build
    /// output that `lane-trash-purge` has not deleted yet (default 6). A
    /// snap taken meanwhile would pin that output again; after this long the
    /// lane is snapped anyway, with a warning, so it keeps its undo net.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash_wait_hours: Option<u64>,
}

impl SnapConfig {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub fn keep_hourly(&self) -> u32 {
        self.keep_hourly.unwrap_or(6)
    }
    pub fn keep_daily(&self) -> u32 {
        self.keep_daily.unwrap_or(3)
    }
    pub fn pause_below_gib(&self) -> u64 {
        self.pause_below_gib.unwrap_or(120)
    }
    pub fn stop_below_gib(&self) -> u64 {
        self.stop_below_gib.unwrap_or(20)
    }
    pub fn thin_below_gib(&self) -> u64 {
        self.thin_below_gib.unwrap_or(80)
    }
    pub fn thin_batch(&self) -> usize {
        self.thin_batch.unwrap_or(2).max(1)
    }
    pub fn thin_pause_secs(&self) -> u64 {
        self.thin_pause_secs.unwrap_or(30)
    }
    pub fn thin_max_batches(&self) -> usize {
        self.thin_max_batches.unwrap_or(10)
    }
    pub fn trash_wait_hours(&self) -> u64 {
        self.trash_wait_hours.unwrap_or(6)
    }
}

/// Check the `build_subvolumes` list: each entry a plain relative path
/// inside the lane (no `..`, not absolute, not empty), not `.git`, `.scratch`
/// or `.grove-trash`, no duplicates, and none inside another (a subvolume
/// inside a build subvolume would be lost when the outer one is replaced).
pub fn validate_build_subvolumes(list: &[String]) -> Result<Vec<PathBuf>, String> {
    let mut out: Vec<PathBuf> = Vec::new();
    for raw in list {
        let rel = PathBuf::from(raw.trim_end_matches('/'));
        let plain = !raw.is_empty()
            && rel.components().next().is_some()
            && rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)));
        if !plain {
            return Err(format!(
                "build_subvolumes: '{raw}' is not a plain path inside the lane"
            ));
        }
        let first = rel.components().next().unwrap().as_os_str();
        if first == ".git" || first == ".scratch" || first == crate::config::repo::TRASH_DIR {
            return Err(format!("build_subvolumes: '{raw}' is reserved"));
        }
        for other in &out {
            if other == &rel {
                return Err(format!("build_subvolumes: '{raw}' is listed twice"));
            }
            if rel.starts_with(other) || other.starts_with(&rel) {
                return Err(format!(
                    "build_subvolumes: '{raw}' and '{}' are inside each other",
                    other.display()
                ));
            }
        }
        out.push(rel);
    }
    Ok(out)
}

/// Folder inside a lane that holds old build folders after a conversion,
/// for `lane-trash-purge` to delete slowly. It holds a `.gitignore` of `*`,
/// so git ignores it.
pub const TRASH_DIR: &str = ".grove-trash";

/// The build subvolume list and snap settings of the repo at `work_dir`.
/// A missing config file gives an empty list and the default settings.
pub fn lane_layout(work_dir: &Path) -> Result<(Vec<PathBuf>, SnapConfig), String> {
    let cfg = PerRepoConfig::load(work_dir)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    Ok((validate_build_subvolumes(&cfg.build_subvolumes)?, cfg.snap))
}

impl PerRepoConfig {
    /// Load per-repo config from `<work_dir>/.grove/config.json`.
    /// Returns `Ok(None)` if the file does not exist.
    pub fn load(work_dir: &Path) -> Result<Option<Self>, RepoConfigError> {
        let path = work_dir.join(".grove").join("config.json");
        if !path.exists() {
            return Ok(None);
        }
        let data = fs::read_to_string(&path)?;
        let config: Self = serde_json::from_str(&data)?;
        if config.schema_version > MAX_SCHEMA_VERSION {
            return Err(RepoConfigError::SchemaTooNew {
                found: config.schema_version,
                max: MAX_SCHEMA_VERSION,
            });
        }
        Ok(Some(config))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use tempfile::TempDir;

    fn write_config(dir: &Path, json: &str) {
        let grove_dir = dir.join(".grove");
        fs::create_dir_all(&grove_dir).unwrap();
        fs::write(grove_dir.join("config.json"), json).unwrap();
    }

    #[test]
    fn missing_file_returns_none() {
        let dir = TempDir::new().unwrap();
        let result = PerRepoConfig::load(dir.path()).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn round_trip_with_launch_overrides() {
        let dir = TempDir::new().unwrap();
        let original = PerRepoConfig {
            schema_version: 1,
            launch: Some(LaunchOverride {
                terminal: Some("wezterm".to_string()),
                wezterm_path: Some(PathBuf::from("/usr/bin/wezterm")),
                shell_command: Some("fish -l".to_string()),
            }),
            default_base: Some("main".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string_pretty(&original).unwrap();
        write_config(dir.path(), &json);
        let loaded = PerRepoConfig::load(dir.path()).unwrap().unwrap();
        let loaded_json = serde_json::to_string_pretty(&loaded).unwrap();
        assert_eq!(json, loaded_json);
    }

    #[test]
    fn schema_too_new_errors() {
        let dir = TempDir::new().unwrap();
        let json = format!(
            r#"{{"schema_version": {}, "launch": null, "default_base": null}}"#,
            MAX_SCHEMA_VERSION + 1
        );
        write_config(dir.path(), &json);
        let err = PerRepoConfig::load(dir.path()).unwrap_err();
        assert!(matches!(err, RepoConfigError::SchemaTooNew { .. }));
    }

    #[test]
    fn minimal_config_no_optional_fields() {
        let dir = TempDir::new().unwrap();
        write_config(dir.path(), r#"{"schema_version": 1}"#);
        let cfg = PerRepoConfig::load(dir.path()).unwrap().unwrap();
        assert_eq!(cfg.schema_version, 1);
        assert!(cfg.launch.is_none());
        assert!(cfg.default_base.is_none());
        assert!(cfg.build_subvolumes.is_empty());
        assert_eq!(cfg.snap.keep_hourly(), 6);
        assert_eq!(cfg.snap.keep_daily(), 3);
        assert_eq!(cfg.snap.pause_below_gib(), 120);
        assert_eq!(cfg.snap.thin_below_gib(), 80);
    }

    #[test]
    fn build_subvolumes_and_snap_settings_parse() {
        let dir = TempDir::new().unwrap();
        write_config(
            dir.path(),
            r#"{"schema_version": 1,
                "build_subvolumes": ["rust/target", "src/motioncatalyst/BUILD/", "artifacts"],
                "snap": {"keep_hourly": 12, "pause_below_gib": 200, "thin_batch": 0}}"#,
        );
        let (dirs, snap) = lane_layout(dir.path()).unwrap();
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("rust/target"),
                PathBuf::from("src/motioncatalyst/BUILD"),
                PathBuf::from("artifacts")
            ]
        );
        assert_eq!(snap.keep_hourly(), 12);
        assert_eq!(snap.keep_daily(), 3);
        assert_eq!(snap.pause_below_gib(), 200);
        assert_eq!(snap.thin_below_gib(), 80);
        assert_eq!(snap.thin_batch(), 1);
    }

    #[test]
    fn missing_config_gives_empty_layout() {
        let dir = TempDir::new().unwrap();
        let (dirs, snap) = lane_layout(dir.path()).unwrap();
        assert!(dirs.is_empty());
        assert_eq!(snap, SnapConfig::default());
    }

    #[test]
    fn unknown_snap_key_is_an_error() {
        let dir = TempDir::new().unwrap();
        write_config(
            dir.path(),
            r#"{"schema_version": 1, "snap": {"keep_hourli": 2}}"#,
        );
        assert!(lane_layout(dir.path()).is_err());
    }

    #[test]
    fn bad_build_subvolume_entries_are_refused() {
        let bad = |v: &[&str]| {
            validate_build_subvolumes(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>()).is_err()
        };
        assert!(bad(&["/abs"]));
        assert!(bad(&["../up"]));
        assert!(bad(&["a/../b"]));
        assert!(bad(&[""]));
        assert!(bad(&[".git"]));
        assert!(bad(&[".scratch/x"]));
        assert!(bad(&[".grove-trash"]));
        assert!(bad(&["a", "a/"]));
        assert!(bad(&["rust", "rust/target"]));
        assert!(!bad(&["rust/target", "rust/target2"]));
    }
}

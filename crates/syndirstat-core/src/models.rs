use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::tree::ScanTree;

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFolder {
    pub name: String,
    pub path: String,
    pub is_recycle: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub id: String,
    pub name: String,
    pub mount_path: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub percent_used: f64,
    pub filesystem_type: String,
    pub is_synology: bool,
    #[serde(default)]
    pub shares: Vec<SharedFolder>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionStat {
    pub ext: String,
    pub size: u64,
    pub allocated: u64,
    pub count: u64,
    pub percentage: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessError {
    pub path: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BtrfsInfo {
    pub is_btrfs: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mount_point: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mount_options: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub compression: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subvolume: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub unaccounted_gap: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareSize {
    pub name: String,
    pub size: u64,
    pub allocated: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BloatCategory {
    SynologyDrive,
    RecycleBin,
    SynoMetadata,
    Docker,
    Snapshots,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatEntry {
    pub category: BloatCategory,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub file_count: u64,
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatReport {
    #[serde(default)]
    pub entries: Vec<BloatEntry>,
    pub stale_bytes: u64,
    pub stale_files: u64,
    pub stale_access_days: u32,
}

impl BloatReport {
    pub fn get(&self, category: BloatCategory) -> Option<&BloatEntry> {
        self.entries.iter().find(|e| e.category == category)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanOptions {
    pub skip_snapshots: bool,
    pub one_filesystem: bool,
    pub scan_dsm_internals: bool,
    pub stale_access_days: u32,
    #[serde(default)]
    pub exclude_patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub estimated_bytes: u64,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            skip_snapshots: true,
            one_filesystem: true,
            scan_dsm_internals: true,
            stale_access_days: 365,
            exclude_patterns: Vec::new(),
            estimated_bytes: 0,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScanProgress {
    pub active: bool,
    pub current_path: String,
    pub scanned_files: u64,
    pub scanned_dirs: u64,
    pub scanned_bytes: u64,
    pub elapsed_seconds: f64,
    pub scan_rate: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
    pub has_result: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub snapshot_id: String,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub estimated_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanSnapshot {
    pub id: String,
    pub created_at: String,
    pub volume_path: String,
    pub root_path: String,
    pub total_bytes: u64,
    pub total_allocated: u64,
    pub total_files: u64,
    pub total_dirs: u64,
    pub duration_secs: f64,
    pub recycle_bytes: u64,
    pub syno_meta_bytes: u64,
    pub hardlink_saved_bytes: u64,
    pub inaccessible_dirs: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub access_errors: Vec<AccessError>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<ExtensionStat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_info: Option<VolumeInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub btrfs_info: Option<BtrfsInfo>,
    #[serde(default)]
    pub bloat_report: BloatReport,
    #[serde(skip)]
    pub tree: Arc<ScanTree>,
}

fn default_schedule_frequency() -> String {
    "daily".to_string()
}

fn default_schedule_hour() -> i32 {
    3
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanSchedule {
    #[serde(default)]
    pub id: String,
    pub path: String,
    #[serde(default = "default_schedule_frequency")]
    pub frequency: String,
    #[serde(default = "default_schedule_hour")]
    pub hour: i32,
    #[serde(default)]
    pub minute: i32,
    #[serde(default)]
    pub weekday: i32,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    #[serde(default)]
    pub created_at: String,
}

impl Default for ScanSchedule {
    fn default() -> Self {
        Self {
            id: String::new(),
            path: String::new(),
            frequency: default_schedule_frequency(),
            hour: default_schedule_hour(),
            minute: 0,
            weekday: 0,
            enabled: false,
            last_run_at: None,
            next_run_at: None,
            last_status: String::new(),
            last_error: String::new(),
            created_at: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotSummary {
    pub id: String,
    pub created_at: String,
    pub volume_path: String,
    pub root_path: String,
    pub total_bytes: u64,
    pub total_allocated: u64,
    pub total_files: u64,
    pub total_dirs: u64,
    pub duration_secs: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_children: Vec<ShareSize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: String,
    pub name: String,
    pub ext: String,
    pub old_size: u64,
    pub new_size: u64,
    pub size_diff: i64,
    pub old_mtime: i64,
    pub new_mtime: i64,
    pub change: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedDirectory {
    pub path: String,
    pub old_size: u64,
    pub new_size: u64,
    pub size_diff: i64,
    pub old_files: u64,
    pub new_files: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonResult {
    pub base_snapshot_id: String,
    pub base_created_at: String,
    pub target_snapshot_id: String,
    pub target_created_at: String,
    pub path: String,
    pub net_bytes_diff: i64,
    pub net_files_diff: i64,
    pub created_count: u64,
    pub deleted_count: u64,
    pub modified_count: u64,
    pub growing_count: u64,
    pub shrinking_count: u64,
    pub created_files: Vec<ChangedFile>,
    pub deleted_files: Vec<ChangedFile>,
    pub modified_files: Vec<ChangedFile>,
    pub growing_directories: Vec<ChangedDirectory>,
    pub shrinking_directories: Vec<ChangedDirectory>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AlertConfig {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub webhook_url: String,
    #[serde(default)]
    pub volume_percent_threshold: i32,
    #[serde(default)]
    pub growth_gb_threshold: i32,
}

fn default_retention_days() -> i32 {
    30
}

fn default_max_snapshots() -> i32 {
    25
}

fn default_theme() -> String {
    "dark".to_string()
}

fn default_treemap_shading() -> String {
    "cushion".to_string()
}

fn default_treemap_color_by() -> String {
    "extension".to_string()
}

fn default_min_rect_size() -> i32 {
    4
}

fn default_true() -> bool {
    true
}

fn default_stale_access_days() -> u32 {
    365
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    #[serde(default = "default_retention_days")]
    pub retention_days: i32,
    #[serde(default = "default_max_snapshots")]
    pub max_snapshots: i32,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_treemap_shading")]
    pub treemap_shading: String,
    #[serde(default = "default_treemap_color_by")]
    pub treemap_color_by: String,
    #[serde(default = "default_min_rect_size")]
    pub min_rect_size: i32,
    #[serde(default = "default_true")]
    pub skip_snapshots: bool,
    #[serde(default = "default_true")]
    pub one_filesystem: bool,
    #[serde(default = "default_true")]
    pub scan_dsm_internals: bool,
    #[serde(default = "default_stale_access_days")]
    pub stale_access_days: u32,
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_null_default"
    )]
    pub exclude_patterns: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub alerts: AlertConfig,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            retention_days: default_retention_days(),
            max_snapshots: default_max_snapshots(),
            theme: default_theme(),
            treemap_shading: default_treemap_shading(),
            treemap_color_by: default_treemap_color_by(),
            min_rect_size: default_min_rect_size(),
            skip_snapshots: true,
            one_filesystem: true,
            scan_dsm_internals: true,
            stale_access_days: default_stale_access_days(),
            exclude_patterns: Vec::new(),
            alerts: AlertConfig::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedHashRow {
    pub path: String,
    pub size: u64,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub algo: String,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    #[serde(default)]
    pub id: Option<i64>,
    pub created_at: String,
    pub action: String,
    pub dry_run: bool,
    pub group_id: String,
    pub keeper_path: String,
    pub target_path: String,
    #[serde(default)]
    pub dest_path: Option<String>,
    pub logical_bytes: u64,
    pub physical_freed_bytes: u64,
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HashAlgo {
    Xxh3,
    #[default]
    Blake3,
    Sha256,
}

impl HashAlgo {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xxh3 => "xxh3",
            Self::Blake3 => "blake3",
            Self::Sha256 => "sha256",
        }
    }
}

fn default_dedupe_min_size() -> u64 {
    65_536
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExactDedupeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_path: Option<String>,
    #[serde(default = "default_dedupe_min_size")]
    pub min_size: u64,
    #[serde(default)]
    pub hash_algo: HashAlgo,
    #[serde(default = "default_true")]
    pub ignore_eadir: bool,
    #[serde(default)]
    pub include_recycle: bool,
    #[serde(default = "default_true")]
    pub detect_shared_extents: bool,
    #[serde(default)]
    pub xattr_cache: bool,
}

impl Default for ExactDedupeParams {
    fn default() -> Self {
        Self {
            scope_path: None,
            min_size: default_dedupe_min_size(),
            hash_algo: HashAlgo::Blake3,
            ignore_eadir: true,
            include_recycle: false,
            detect_shared_extents: true,
            xattr_cache: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DedupeGroupKind {
    File,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateItem {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub allocated: u64,
    pub mtime: i64,
    pub dev: u64,
    pub ino: u64,
    pub shared_extents: bool,
    pub in_recycle: bool,
    pub is_keeper: bool,
    pub locked_keeper: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub id: String,
    pub kind: DedupeGroupKind,
    pub hash: String,
    pub size: u64,
    pub reclaimable_bytes: u64,
    pub physical_reclaimable_bytes: u64,
    pub already_reflinked: bool,
    pub items: Vec<DuplicateItem>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DedupeProgress {
    pub stage: String,
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_hashed: u64,
    pub pool_mode: String,
    pub active: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DuplicateReport {
    pub snapshot_id: String,
    pub root_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_path: Option<String>,
    pub min_size_bytes: u64,
    pub hash_algo: HashAlgo,
    pub groups_count: usize,
    pub folder_groups_count: usize,
    pub file_groups_count: usize,
    pub duplicate_files_count: usize,
    pub reclaimable_bytes: u64,
    pub physical_reclaimable_bytes: u64,
    pub files_examined: usize,
    pub files_hashed: usize,
    pub duration_secs: f64,
    #[serde(default)]
    pub groups: Vec<DuplicateGroup>,
}

/// Converts a Unix timestamp (seconds since 1970-01-01T00:00:00Z) to an RFC3339 UTC string.
pub fn unix_to_rfc3339(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_rfc3339() -> String {
    unix_to_rfc3339(now_unix_secs())
}

static UUID_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn new_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let mut filled = false;

    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom")
            && f.read_exact(&mut bytes).is_ok()
        {
            filled = true;
        }
    }

    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let seq = UUID_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        let mut s1 = nanos ^ (pid << 16) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut s2 = nanos.wrapping_add(seq).rotate_left(17) ^ 0xBF58_476D_1CE4_E5B9;
        for chunk in [&mut s1, &mut s2] {
            *chunk = (*chunk ^ (*chunk >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            *chunk = (*chunk ^ (*chunk >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            *chunk ^= *chunk >> 31;
        }
        bytes[..8].copy_from_slice(&s1.to_le_bytes());
        bytes[8..].copy_from_slice(&s2.to_le_bytes());
    }

    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_unix_timestamps_as_rfc3339() {
        assert_eq!(unix_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_to_rfc3339(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(unix_to_rfc3339(1_796_321_911), "2026-12-03T18:18:31Z");
    }

    #[test]
    fn generates_distinct_v4_uuids() {
        let a = new_uuid_v4();
        let b = new_uuid_v4();
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        assert_eq!(&a[14..15], "4");
    }

    #[test]
    fn serializes_bloat_category_as_snake_case() {
        assert_eq!(
            serde_json::to_string(&BloatCategory::SynologyDrive).unwrap(),
            "\"synology_drive\""
        );
        assert_eq!(
            serde_json::to_string(&BloatCategory::RecycleBin).unwrap(),
            "\"recycle_bin\""
        );
        assert_eq!(
            serde_json::to_string(&BloatCategory::SynoMetadata).unwrap(),
            "\"syno_metadata\""
        );
        assert_eq!(
            serde_json::to_string(&BloatCategory::Docker).unwrap(),
            "\"docker\""
        );
        assert_eq!(
            serde_json::to_string(&BloatCategory::Snapshots).unwrap(),
            "\"snapshots\""
        );
    }

    #[test]
    fn deserializes_v120_app_settings_with_milestone1_defaults() {
        let legacy = br#"{
            "retention_days": 14,
            "max_snapshots": 10,
            "theme": "light",
            "treemap_shading": "flat",
            "treemap_color_by": "folder",
            "min_rect_size": 8,
            "skip_snapshots": false,
            "one_filesystem": false,
            "exclude_patterns": null,
            "alerts": {
                "webhook_url": "https://hooks.example.test/abc",
                "volume_percent_threshold": 90,
                "growth_gb_threshold": 50
            }
        }"#;
        let parsed: AppSettings = serde_json::from_slice(legacy).unwrap();
        assert_eq!(parsed.retention_days, 14);
        assert_eq!(parsed.max_snapshots, 10);
        assert_eq!(parsed.theme, "light");
        assert!(!parsed.skip_snapshots);
        assert!(!parsed.one_filesystem);
        assert!(parsed.scan_dsm_internals);
        assert_eq!(parsed.stale_access_days, 365);
        assert!(parsed.exclude_patterns.is_empty());
        assert_eq!(parsed.alerts.volume_percent_threshold, 90);
    }
}

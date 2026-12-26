use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::tree::ScanTree;

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_u16(v: &u16) -> bool {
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_dedupe_mode: Option<DedupeMode>,
    #[serde(default)]
    pub dedupe_alert_gb: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dedupe_groups: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dedupe_reclaimable_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dedupe_at: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_dedupe_note: String,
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
            auto_dedupe_mode: None,
            dedupe_alert_gb: 0.0,
            last_dedupe_groups: None,
            last_dedupe_reclaimable_bytes: None,
            last_dedupe_at: None,
            last_dedupe_note: String::new(),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DedupeMode {
    #[default]
    Exact,
    Image,
    Video,
    Archive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveMode {
    WholeOnly,
    #[default]
    HeaderCrcXray,
    DeepStream,
}

fn default_nested_depth() -> u8 {
    1
}

fn default_max_archive_ram_mb() -> u64 {
    64
}

fn deserialize_clamped_nested_depth<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(u8::deserialize(deserializer)?.min(3))
}

fn deserialize_clamped_max_archive_ram_mb<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(u64::deserialize(deserializer)?.clamp(1, 512))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ArchiveDedupeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_path: Option<String>,
    #[serde(default = "default_dedupe_min_size")]
    pub min_size: u64,
    #[serde(default)]
    pub archive_mode: ArchiveMode,
    #[serde(
        default = "default_nested_depth",
        deserialize_with = "deserialize_clamped_nested_depth"
    )]
    pub nested_depth: u8,
    #[serde(
        default = "default_max_archive_ram_mb",
        deserialize_with = "deserialize_clamped_max_archive_ram_mb"
    )]
    pub max_archive_ram_mb: u64,
    #[serde(default = "default_true")]
    pub ignore_eadir: bool,
    #[serde(default)]
    pub include_recycle: bool,
}

impl Default for ArchiveDedupeParams {
    fn default() -> Self {
        Self {
            scope_path: None,
            min_size: default_dedupe_min_size(),
            archive_mode: ArchiveMode::HeaderCrcXray,
            nested_depth: default_nested_depth(),
            max_archive_ram_mb: default_max_archive_ram_mb(),
            ignore_eadir: true,
            include_recycle: false,
        }
    }
}

impl ArchiveDedupeParams {
    pub fn effective_nested_depth(&self) -> u8 {
        self.nested_depth.min(3)
    }

    pub fn effective_max_archive_ram_mb(&self) -> u64 {
        self.max_archive_ram_mb.clamp(1, 512)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveEntryRow {
    pub archive_path: String,
    pub archive_size: u64,
    pub archive_mtime_sec: i64,
    pub archive_mtime_nsec: u32,
    pub entry_path: String,
    pub uncompressed_size: u64,
    pub crc32: u32,
    pub block_offset: u64,
    pub depth: u8,
    #[serde(default)]
    pub indexed_depth: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageHashType {
    #[default]
    #[serde(alias = "pHash", alias = "phash")]
    PHash,
    #[serde(alias = "dHash", alias = "dhash")]
    DHash,
    #[serde(alias = "wHash", alias = "whash")]
    WHash,
    #[serde(alias = "Haar")]
    Haar,
    #[serde(alias = "CNN")]
    Cnn,
}

impl ImageHashType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PHash => "p_hash",
            Self::DHash => "d_hash",
            Self::WHash => "w_hash",
            Self::Haar => "haar",
            Self::Cnn => "cnn",
        }
    }
}

fn default_image_hash_bits() -> u16 {
    256
}

fn default_image_similarity_pct() -> f32 {
    95.0
}

fn normalize_image_hash_bits(bits: u16) -> u16 {
    match bits {
        0 => 256,
        1..=160 => 64,
        _ => 256,
    }
}

fn clamp_image_similarity_pct(pct: f32) -> f32 {
    if pct.is_nan() {
        95.0
    } else {
        pct.clamp(85.0, 100.0)
    }
}

fn deserialize_normalized_hash_bits<'de, D>(deserializer: D) -> Result<u16, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(normalize_image_hash_bits(u16::deserialize(deserializer)?))
}

fn deserialize_clamped_similarity_pct<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clamp_image_similarity_pct(f32::deserialize(deserializer)?))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImageDedupeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_path: Option<String>,
    #[serde(default)]
    pub min_size: u64,
    #[serde(default)]
    pub hash_type: ImageHashType,
    #[serde(
        default = "default_image_hash_bits",
        deserialize_with = "deserialize_normalized_hash_bits"
    )]
    pub hash_bits: u16,
    #[serde(
        default = "default_image_similarity_pct",
        deserialize_with = "deserialize_clamped_similarity_pct"
    )]
    pub similarity_pct: f32,
    #[serde(default = "default_true")]
    pub flag_corrupt_jpeg: bool,
    #[serde(default = "default_true")]
    pub ignore_eadir: bool,
    #[serde(default)]
    pub include_recycle: bool,
}

impl Default for ImageDedupeParams {
    fn default() -> Self {
        Self {
            scope_path: None,
            min_size: 0,
            hash_type: ImageHashType::PHash,
            hash_bits: default_image_hash_bits(),
            similarity_pct: default_image_similarity_pct(),
            flag_corrupt_jpeg: true,
            ignore_eadir: true,
            include_recycle: false,
        }
    }
}

impl ImageDedupeParams {
    pub fn effective_hash_bits(&self) -> u16 {
        normalize_image_hash_bits(self.hash_bits)
    }

    pub fn effective_similarity_pct(&self) -> f32 {
        clamp_image_similarity_pct(self.similarity_pct)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HwAccelMode {
    #[default]
    Auto,
    Vaapi,
    Qsv,
    None,
}

impl HwAccelMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vaapi => "vaapi",
            Self::Qsv => "qsv",
            Self::None => "none",
        }
    }
}

fn default_video_duration_tolerance_pct() -> f32 {
    5.0
}

fn default_video_min_clip_ratio_pct() -> f32 {
    10.0
}

fn default_video_audio_sim_pct() -> f32 {
    80.0
}

fn clamp_duration_tolerance_pct(pct: f32) -> f32 {
    if pct.is_nan() {
        default_video_duration_tolerance_pct()
    } else {
        pct.clamp(0.0, 50.0)
    }
}

fn clamp_min_clip_ratio_pct(pct: f32) -> f32 {
    if pct.is_nan() {
        default_video_min_clip_ratio_pct()
    } else {
        pct.clamp(1.0, 100.0)
    }
}

fn clamp_audio_sim_pct(pct: f32) -> f32 {
    if pct.is_nan() {
        default_video_audio_sim_pct()
    } else {
        pct.clamp(50.0, 100.0)
    }
}

fn deserialize_clamped_duration_tolerance<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clamp_duration_tolerance_pct(f32::deserialize(
        deserializer,
    )?))
}

fn deserialize_clamped_min_clip_ratio<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clamp_min_clip_ratio_pct(f32::deserialize(deserializer)?))
}

fn deserialize_clamped_audio_sim<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(clamp_audio_sim_pct(f32::deserialize(deserializer)?))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoDedupeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_path: Option<String>,
    #[serde(default)]
    pub min_size: u64,
    #[serde(
        default = "default_video_duration_tolerance_pct",
        deserialize_with = "deserialize_clamped_duration_tolerance"
    )]
    pub duration_tolerance_pct: f32,
    #[serde(default = "default_true")]
    pub cut_ends: bool,
    #[serde(default)]
    pub enable_partial_clips: bool,
    #[serde(
        default = "default_video_min_clip_ratio_pct",
        deserialize_with = "deserialize_clamped_min_clip_ratio"
    )]
    pub min_clip_ratio_pct: f32,
    #[serde(
        default = "default_video_audio_sim_pct",
        deserialize_with = "deserialize_clamped_audio_sim"
    )]
    pub audio_sim_pct: f32,
    #[serde(default)]
    pub hwaccel: HwAccelMode,
    #[serde(default = "default_true")]
    pub ignore_eadir: bool,
    #[serde(default)]
    pub include_recycle: bool,
}

impl Default for VideoDedupeParams {
    fn default() -> Self {
        Self {
            scope_path: None,
            min_size: 0,
            duration_tolerance_pct: default_video_duration_tolerance_pct(),
            cut_ends: true,
            enable_partial_clips: false,
            min_clip_ratio_pct: default_video_min_clip_ratio_pct(),
            audio_sim_pct: default_video_audio_sim_pct(),
            hwaccel: HwAccelMode::Auto,
            ignore_eadir: true,
            include_recycle: false,
        }
    }
}

impl VideoDedupeParams {
    pub fn effective_duration_tolerance_pct(&self) -> f32 {
        clamp_duration_tolerance_pct(self.duration_tolerance_pct)
    }

    pub fn effective_min_clip_ratio_pct(&self) -> f32 {
        clamp_min_clip_ratio_pct(self.min_clip_ratio_pct)
    }

    pub fn effective_audio_sim_pct(&self) -> f32 {
        clamp_audio_sim_pct(self.audio_sim_pct)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaCapabilities {
    pub ffmpeg_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ffmpeg_path: Option<String>,
    #[serde(default)]
    pub hwaccels: Vec<String>,
    pub vaapi: bool,
    pub qsv: bool,
    pub onnx_model_available: bool,
    #[serde(default)]
    pub onnx_backend: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoStoryboard {
    pub frames: u8,
    pub duration_ms: u64,
    pub jpeg_bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSignatureRow {
    pub path: String,
    pub mtime_ns: i64,
    pub size: u64,
    pub kind: String,
    pub hash_type: String,
    pub hash_bits: u16,
    pub signature_blob: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub codec: Option<String>,
    pub bitrate: Option<u32>,
    pub exif_fields: u16,
    pub exif_timestamp: Option<i64>,
    pub corrupt: bool,
    pub corrupt_reason: Option<String>,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DedupeGroupKind {
    #[default]
    File,
    Folder,
    ArchiveEntry,
    Image,
    Video,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "is_false")]
    pub virtual_archive_entry: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similarity_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub lossless: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exif_timestamp: Option<i64>,
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub exif_fields: u16,
    #[serde(default, skip_serializing_if = "is_false")]
    pub corrupt: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "corrupt_reason"
    )]
    pub defect_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_offset_secs: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_non_shared: Option<u64>,
}

impl DuplicateItem {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        path: String,
        name: String,
        size: u64,
        allocated: u64,
        mtime: i64,
        dev: u64,
        ino: u64,
        in_recycle: bool,
    ) -> Self {
        Self {
            path,
            name,
            size,
            allocated,
            mtime,
            dev,
            ino,
            in_recycle,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub id: String,
    pub kind: DedupeGroupKind,
    pub hash: String,
    pub size: u64,
    pub reclaimable_bytes: u64,
    pub physical_reclaimable_bytes: u64,
    pub already_reflinked: bool,
    pub items: Vec<DuplicateItem>,
    #[serde(default)]
    pub mode: DedupeMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similarity_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_offset_secs: Option<f64>,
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
    #[serde(default)]
    pub mode: DedupeMode,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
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

    #[test]
    fn archive_dedupe_params_defaults_and_nested_depth_clamp() {
        let defaults = ArchiveDedupeParams::default();
        assert_eq!(defaults.min_size, 65_536);
        assert_eq!(defaults.archive_mode, ArchiveMode::HeaderCrcXray);
        assert_eq!(defaults.nested_depth, 1);
        assert_eq!(defaults.max_archive_ram_mb, 64);
        assert!(defaults.ignore_eadir);
        assert!(!defaults.include_recycle);

        let raw =
            br#"{"nested_depth": 9, "archive_mode": "deep_stream", "max_archive_ram_mb": 4096}"#;
        let parsed: ArchiveDedupeParams = serde_json::from_slice(raw).unwrap();
        assert_eq!(parsed.nested_depth, 3);
        assert_eq!(parsed.effective_nested_depth(), 3);
        assert_eq!(parsed.max_archive_ram_mb, 512);
        assert_eq!(parsed.effective_max_archive_ram_mb(), 512);
        assert_eq!(parsed.archive_mode, ArchiveMode::DeepStream);
        assert_eq!(parsed.min_size, 65_536);

        let zero_ram: ArchiveDedupeParams =
            serde_json::from_slice(br#"{"max_archive_ram_mb": 0}"#).unwrap();
        assert_eq!(zero_ram.max_archive_ram_mb, 1);
        assert_eq!(zero_ram.effective_max_archive_ram_mb(), 1);
    }

    #[test]
    fn v200_duplicate_report_json_remains_backward_compatible() {
        let v2_json = br#"{
            "snapshot_id": "snap-1",
            "root_path": "/volume1/media",
            "min_size_bytes": 65536,
            "hash_algo": "blake3",
            "groups_count": 1,
            "folder_groups_count": 0,
            "file_groups_count": 1,
            "duplicate_files_count": 1,
            "reclaimable_bytes": 1024,
            "physical_reclaimable_bytes": 1024,
            "files_examined": 2,
            "files_hashed": 2,
            "duration_secs": 0.1,
            "groups": [{
                "id": "file:1024:abc",
                "kind": "file",
                "hash": "abc",
                "size": 1024,
                "reclaimable_bytes": 1024,
                "physical_reclaimable_bytes": 1024,
                "already_reflinked": false,
                "items": [{
                    "path": "/volume1/media/a.bin",
                    "name": "a.bin",
                    "size": 1024,
                    "allocated": 4096,
                    "mtime": 1700000000,
                    "dev": 1,
                    "ino": 10,
                    "shared_extents": false,
                    "in_recycle": false,
                    "is_keeper": true,
                    "locked_keeper": false
                }]
            }]
        }"#;
        let parsed: DuplicateReport = serde_json::from_slice(v2_json).unwrap();
        assert_eq!(parsed.mode, DedupeMode::Exact);
        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.groups[0].mode, DedupeMode::Exact);
        assert!(!parsed.groups[0].items[0].virtual_archive_entry);
        assert_eq!(parsed.groups[0].items[0].archive_container, None);

        let reserialized = serde_json::to_string(&parsed).unwrap();
        assert!(!reserialized.contains("virtual_archive_entry"));
        assert!(!reserialized.contains("similarity_pct"));
        assert!(!reserialized.contains("warnings"));
    }

    #[test]
    fn image_dedupe_params_defaults_aliases_and_clamping() {
        let defaults = ImageDedupeParams::default();
        assert_eq!(defaults.hash_type, ImageHashType::PHash);
        assert_eq!(defaults.hash_bits, 256);
        assert!((defaults.similarity_pct - 95.0).abs() < f32::EPSILON);
        assert!(defaults.flag_corrupt_jpeg);
        assert!(defaults.ignore_eadir);
        assert!(!defaults.include_recycle);

        let parsed: ImageDedupeParams =
            serde_json::from_str(r#"{"hash_type":"pHash","hash_bits":32,"similarity_pct":120.0}"#)
                .unwrap();
        assert_eq!(parsed.hash_type, ImageHashType::PHash);
        assert_eq!(parsed.hash_bits, 64);
        assert!((parsed.similarity_pct - 100.0).abs() < f32::EPSILON);

        for (raw, expected) in [
            ("\"pHash\"", ImageHashType::PHash),
            ("\"dHash\"", ImageHashType::DHash),
            ("\"wHash\"", ImageHashType::WHash),
            ("\"Haar\"", ImageHashType::Haar),
            ("\"CNN\"", ImageHashType::Cnn),
            ("\"p_hash\"", ImageHashType::PHash),
            ("\"d_hash\"", ImageHashType::DHash),
            ("\"w_hash\"", ImageHashType::WHash),
            ("\"haar\"", ImageHashType::Haar),
            ("\"cnn\"", ImageHashType::Cnn),
        ] {
            let ht: ImageHashType = serde_json::from_str(raw).unwrap();
            assert_eq!(ht, expected);
        }

        let clamped_low: ImageDedupeParams =
            serde_json::from_str(r#"{"hash_type":"CNN","hash_bits":512,"similarity_pct":50.0}"#)
                .unwrap();
        assert_eq!(clamped_low.hash_type, ImageHashType::Cnn);
        assert_eq!(clamped_low.hash_bits, 256);
        assert!((clamped_low.similarity_pct - 85.0).abs() < f32::EPSILON);
    }

    #[test]
    fn video_dedupe_params_defaults_and_clamping() {
        let defaults = VideoDedupeParams::default();
        assert!((defaults.duration_tolerance_pct - 5.0).abs() < f32::EPSILON);
        assert!(defaults.cut_ends);
        assert!(!defaults.enable_partial_clips);
        assert!((defaults.min_clip_ratio_pct - 10.0).abs() < f32::EPSILON);
        assert!((defaults.audio_sim_pct - 80.0).abs() < f32::EPSILON);
        assert_eq!(defaults.hwaccel, HwAccelMode::Auto);
        assert!(defaults.ignore_eadir);
        assert!(!defaults.include_recycle);

        let high: VideoDedupeParams = serde_json::from_str(
            r#"{"duration_tolerance_pct":99.0,"min_clip_ratio_pct":150.0,"audio_sim_pct":120.0,"hwaccel":"vaapi"}"#,
        )
        .unwrap();
        assert!((high.duration_tolerance_pct - 50.0).abs() < f32::EPSILON);
        assert!((high.min_clip_ratio_pct - 100.0).abs() < f32::EPSILON);
        assert!((high.audio_sim_pct - 100.0).abs() < f32::EPSILON);
        assert_eq!(high.hwaccel, HwAccelMode::Vaapi);

        let low: VideoDedupeParams = serde_json::from_str(
            r#"{"duration_tolerance_pct":-5.0,"min_clip_ratio_pct":0.0,"audio_sim_pct":10.0,"hwaccel":"none"}"#,
        )
        .unwrap();
        assert!((low.duration_tolerance_pct - 0.0).abs() < f32::EPSILON);
        assert!((low.min_clip_ratio_pct - 1.0).abs() < f32::EPSILON);
        assert!((low.audio_sim_pct - 50.0).abs() < f32::EPSILON);
        assert_eq!(low.hwaccel, HwAccelMode::None);
    }
}

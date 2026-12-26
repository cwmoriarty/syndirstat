use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::db::Database;
use crate::models::{
    DedupeGroupKind, DedupeMode, DuplicateReport, JournalEntry, now_rfc3339, now_unix_secs,
};
use crate::platform::{ExtentSummary, PlatformOps};
use crate::volumes::lexical_clean;

const HASH_BUF_SIZE: usize = 131_072;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimePref {
    #[default]
    Oldest,
    Newest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeepPolicy {
    pub preferred_roots: Vec<String>,
    pub protected_roots: Vec<String>,
    pub time_pref: TimePref,
    pub prefer_clean_paths: bool,
}

impl Default for KeepPolicy {
    fn default() -> Self {
        Self {
            preferred_roots: Vec::new(),
            protected_roots: Vec::new(),
            time_pref: TimePref::Oldest,
            prefer_clean_paths: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemediationAction {
    #[default]
    Recycle,
    Reflink,
    Hardlink,
    Delete,
}

impl RemediationAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Recycle => "recycle",
            Self::Reflink => "reflink",
            Self::Hardlink => "hardlink",
            Self::Delete => "delete",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemediationOp {
    pub group_id: String,
    pub keeper_path: String,
    pub target_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemediationRequest {
    pub action: RemediationAction,
    #[serde(default = "default_true")]
    pub dry_run: bool,
    pub confirm_permanent: bool,
    pub create_recycle_if_missing: bool,
    pub scan_root: String,
    pub operations: Vec<RemediationOp>,
}

impl Default for RemediationRequest {
    fn default() -> Self {
        Self {
            action: RemediationAction::Recycle,
            dry_run: true,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: String::new(),
            operations: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedItem {
    pub group_id: String,
    pub keeper_path: String,
    pub target_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest_path: Option<String>,
    pub eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub apparent_bytes: u64,
    pub physical_freed_bytes: u64,
    pub pinned_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemediationPlan {
    pub action: RemediationAction,
    pub apparent_bytes: u64,
    pub physical_freed_bytes: u64,
    pub pinned_bytes: u64,
    pub eligible_count: usize,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub items: Vec<PlannedItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemOutcome {
    pub group_id: String,
    pub keeper_path: String,
    pub target_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest_path: Option<String>,
    pub succeeded: bool,
    pub skipped: bool,
    pub apparent_bytes: u64,
    pub physical_freed_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemediationOutcome {
    pub dry_run: bool,
    pub succeeded: usize,
    pub failed: usize,
    pub apparent_bytes: u64,
    pub physical_freed_bytes: u64,
    #[serde(default)]
    pub results: Vec<ItemOutcome>,
}

#[derive(Debug, Clone)]
struct RankKey {
    not_corrupt: bool,
    is_recycled: bool,
    intact: bool,
    is_protected: bool,
    preferred_rank: usize,
    duration_ms: u64,
    pixel_area: u64,
    bitrate: u32,
    lossless: bool,
    exif_fields: u16,
    effective_time: i64,
    mtime: i64,
    noisy: bool,
    depth: usize,
    name_len: usize,
    path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaRankKind {
    None,
    Image,
    Video,
}

/// Applies deterministic `KeepPolicy` ranking across every duplicate group in `report`.
pub fn apply_keep_policy(report: &mut DuplicateReport, policy: &KeepPolicy) {
    let preferred_roots = clean_roots(&policy.preferred_roots);
    let protected_roots = clean_roots(&policy.protected_roots);

    for group in &mut report.groups {
        if group.items.is_empty() {
            continue;
        }
        let media_kind = if group.mode == DedupeMode::Video || group.kind == DedupeGroupKind::Video
        {
            MediaRankKind::Video
        } else if group.mode == DedupeMode::Image || group.kind == DedupeGroupKind::Image {
            MediaRankKind::Image
        } else {
            MediaRankKind::None
        };

        let mut ranked: Vec<(crate::models::DuplicateItem, RankKey)> = group
            .items
            .drain(..)
            .map(|mut item| {
                let clean_path = lexical_clean(Path::new(&item.path));
                let is_protected = path_matches_any(&clean_path, &protected_roots).is_some();
                let is_locked = is_protected || item.virtual_archive_entry;
                item.locked_keeper = is_locked;

                let is_recycled = item.in_recycle || has_recycle_component(&clean_path);
                let intact = check_item_intact(&item, &clean_path, group.kind, item.size);
                let preferred_rank =
                    path_matches_any(&clean_path, &preferred_roots).unwrap_or(usize::MAX);
                let file_name = if item.name.is_empty() {
                    clean_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                } else {
                    item.name.clone()
                };
                let duration_ms = item.duration_ms.unwrap_or_else(|| {
                    item.duration_secs
                        .filter(|s| s.is_finite() && *s > 0.0)
                        .map(|s| (s * 1000.0).round() as u64)
                        .unwrap_or(0)
                });
                let pixel_area = u64::from(item.width.unwrap_or(0))
                    .saturating_mul(u64::from(item.height.unwrap_or(0)));
                let bitrate = item.bitrate.or(item.bitrate_kbps).unwrap_or(0);
                let key = RankKey {
                    not_corrupt: !item.corrupt,
                    is_recycled,
                    intact,
                    is_protected: is_locked,
                    preferred_rank,
                    duration_ms,
                    pixel_area,
                    bitrate,
                    lossless: item.lossless,
                    exif_fields: item.exif_fields,
                    effective_time: item.exif_timestamp.unwrap_or(item.mtime),
                    mtime: item.mtime,
                    noisy: is_noisy_filename(&file_name),
                    depth: clean_path.components().count(),
                    name_len: file_name.len(),
                    path: item.path.clone(),
                };
                (item, key)
            })
            .collect();

        ranked.sort_by(|(_, a), (_, b)| compare_rank_keys(a, b, policy, media_kind));

        group.items = ranked
            .into_iter()
            .enumerate()
            .map(|(idx, (mut item, _))| {
                item.is_keeper = idx == 0;
                item
            })
            .collect();

        if media_kind != MediaRankKind::None && !group.items.is_empty() {
            let group_sim_is_100 = group
                .similarity_pct
                .is_some_and(|s| (s - 100.0).abs() <= f32::EPSILON);
            group.items[0].similarity_pct = Some(100.0);
            for item in group.items.iter_mut().skip(1) {
                let stale_hundred = item.similarity_pct == Some(100.0) && !group_sim_is_100;
                if item.similarity_pct.is_none() || stale_hundred {
                    item.similarity_pct = group.similarity_pct;
                }
            }
            group.size = group.items[0].size;
            group.reclaimable_bytes = group.items.iter().skip(1).map(|i| i.size).sum();
            group.physical_reclaimable_bytes = if group.already_reflinked {
                0
            } else {
                group
                    .items
                    .iter()
                    .skip(1)
                    .map(|i| i.physical_non_shared.unwrap_or(i.size).min(i.size))
                    .sum()
            };
        } else if !group.items.is_empty() && group.kind != DedupeGroupKind::ArchiveEntry {
            let has_item_phys = group.items.iter().any(|i| i.physical_non_shared.is_some());
            if has_item_phys {
                group.physical_reclaimable_bytes = if group.already_reflinked {
                    0
                } else {
                    group
                        .items
                        .iter()
                        .skip(1)
                        .map(|i| i.physical_non_shared.unwrap_or(i.size).min(i.size))
                        .sum()
                };
            }
        }
    }

    if matches!(report.mode, DedupeMode::Image | DedupeMode::Video) && !report.groups.is_empty() {
        report.reclaimable_bytes = report.groups.iter().map(|g| g.reclaimable_bytes).sum();
        report.physical_reclaimable_bytes = report
            .groups
            .iter()
            .map(|g| g.physical_reclaimable_bytes)
            .sum();
    } else if report.mode == DedupeMode::Exact
        && !report.groups.is_empty()
        && report
            .groups
            .iter()
            .all(|g| g.kind == DedupeGroupKind::File)
        && report
            .groups
            .iter()
            .any(|g| g.items.iter().any(|i| i.physical_non_shared.is_some()))
    {
        report.physical_reclaimable_bytes = report
            .groups
            .iter()
            .map(|g| g.physical_reclaimable_bytes)
            .sum();
    }
}

fn compare_rank_keys(
    a: &RankKey,
    b: &RankKey,
    policy: &KeepPolicy,
    media_kind: MediaRankKind,
) -> std::cmp::Ordering {
    let base = b
        .not_corrupt
        .cmp(&a.not_corrupt)
        .then_with(|| a.is_recycled.cmp(&b.is_recycled))
        .then_with(|| b.intact.cmp(&a.intact))
        .then_with(|| b.is_protected.cmp(&a.is_protected))
        .then_with(|| a.preferred_rank.cmp(&b.preferred_rank));

    let time_ord = match policy.time_pref {
        TimePref::Oldest => a.mtime.cmp(&b.mtime),
        TimePref::Newest => b.mtime.cmp(&a.mtime),
    };

    let base = match media_kind {
        MediaRankKind::Video => base
            .then_with(|| b.duration_ms.cmp(&a.duration_ms))
            .then_with(|| b.pixel_area.cmp(&a.pixel_area))
            .then_with(|| b.bitrate.cmp(&a.bitrate))
            .then(time_ord),
        MediaRankKind::Image => {
            let media_time_ord = match policy.time_pref {
                TimePref::Oldest => a.effective_time.cmp(&b.effective_time),
                TimePref::Newest => b.effective_time.cmp(&a.effective_time),
            };
            base.then_with(|| b.pixel_area.cmp(&a.pixel_area))
                .then_with(|| b.lossless.cmp(&a.lossless))
                .then_with(|| b.exif_fields.cmp(&a.exif_fields))
                .then(media_time_ord)
        }
        MediaRankKind::None => base.then(time_ord),
    };

    if policy.prefer_clean_paths {
        base.then_with(|| a.noisy.cmp(&b.noisy))
            .then_with(|| a.depth.cmp(&b.depth))
            .then_with(|| a.name_len.cmp(&b.name_len))
            .then_with(|| a.path.cmp(&b.path))
    } else {
        base.then_with(|| a.path.cmp(&b.path))
    }
}

fn clean_roots(roots: &[String]) -> Vec<PathBuf> {
    roots
        .iter()
        .filter(|r| !r.trim().is_empty())
        .map(|r| lexical_clean(Path::new(r)))
        .collect()
}

fn path_matches_any(clean_path: &Path, roots: &[PathBuf]) -> Option<usize> {
    roots.iter().position(|root| clean_path.starts_with(root))
}

fn has_recycle_component(path: &Path) -> bool {
    path.components().any(|comp| match comp {
        Component::Normal(name) => name == OsStr::new("#recycle"),
        _ => false,
    })
}

fn check_item_intact(
    item: &crate::models::DuplicateItem,
    clean_path: &Path,
    kind: DedupeGroupKind,
    expected_size: u64,
) -> bool {
    if item.corrupt {
        return false;
    }
    if kind == DedupeGroupKind::ArchiveEntry && item.virtual_archive_entry {
        let container_raw = item
            .archive_container
            .as_deref()
            .or_else(|| item.path.split_once("::").map(|(c, _)| c));
        let Some(container_raw) = container_raw else {
            return false;
        };
        let clean_container = lexical_clean(Path::new(container_raw));
        let Ok(meta) = fs::symlink_metadata(&clean_container) else {
            return false;
        };
        return !meta.file_type().is_symlink() && meta.is_file();
    }
    let Ok(meta) = fs::symlink_metadata(clean_path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    match kind {
        DedupeGroupKind::File
        | DedupeGroupKind::ArchiveEntry
        | DedupeGroupKind::Image
        | DedupeGroupKind::Video => meta.is_file() && meta.len() == expected_size,
        DedupeGroupKind::Folder => meta.is_dir(),
    }
}

fn is_noisy_filename(name: &str) -> bool {
    if name.ends_with('~') {
        return true;
    }
    if let Some(stem) = Path::new(name).file_stem()
        && stem.to_string_lossy().ends_with('~')
    {
        return true;
    }
    if contains_paren_digits(name.as_bytes()) {
        return true;
    }
    contains_word_copy(name.as_bytes())
}

fn contains_paren_digits(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b')' {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn contains_word_copy(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    for i in 0..=bytes.len() - 4 {
        if bytes[i..i + 4].eq_ignore_ascii_case(b"copy") {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let next_ok = i + 4 == bytes.len() || !bytes[i + 4].is_ascii_alphanumeric();
            if prev_ok && next_ok {
                return true;
            }
        }
    }
    false
}

fn is_volume_dir_name(name: &[u8]) -> bool {
    let lower: Vec<u8> = name.iter().map(u8::to_ascii_lowercase).collect();
    let Some(rest) = lower.strip_prefix(b"volume") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    if rest.iter().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(r) = rest
        .strip_prefix(b"usb")
        .or_else(|| rest.strip_prefix(b"sata"))
    {
        return !r.is_empty() && r.iter().all(|b| b.is_ascii_digit());
    }
    false
}

fn path_has_forbidden_dsm_components(path: &Path) -> bool {
    let comps: Vec<Component<'_>> = path.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        let Component::Normal(os_name) = comp else {
            continue;
        };
        let lower = os_name.to_string_lossy().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "@docker"
                | "@synologydrive"
                | "@appstore"
                | "@appdata"
                | "@database"
                | "@activebackup"
                | "@iscsi"
                | "@sharesnap"
                | "#snapshot"
        ) {
            return true;
        }
        if idx >= 1
            && matches!(comps[idx - 1], Component::RootDir)
            && is_volume_dir_name(lower.as_bytes())
            && let Some(Component::Normal(next_os)) = comps.get(idx + 1)
            && next_os.to_string_lossy().starts_with('@')
        {
            return true;
        }
    }
    false
}

fn is_dsm_forbidden_path(raw: &str) -> bool {
    let path = Path::new(raw);
    let clean = lexical_clean(path);
    path_has_forbidden_dsm_components(path) || path_has_forbidden_dsm_components(&clean)
}

fn is_eadir_os(name: &OsStr) -> bool {
    name == OsStr::new("@eaDir") || name == OsStr::new("@syno_ea")
}

#[cfg(unix)]
fn meta_dev(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.dev()
}

#[cfg(not(unix))]
fn meta_dev(_meta: &fs::Metadata) -> u64 {
    0
}

#[cfg(unix)]
fn meta_ino(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn meta_ino(_meta: &fs::Metadata) -> u64 {
    0
}

#[cfg(unix)]
fn meta_nlink(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.nlink()
}

#[cfg(not(unix))]
fn meta_nlink(_meta: &fs::Metadata) -> u64 {
    2
}

#[cfg(target_os = "macos")]
fn is_macos_system_root_symlink(path: &Path) -> bool {
    matches!(path.to_str(), Some("/tmp" | "/var" | "/etc"))
}

#[cfg(not(target_os = "macos"))]
fn is_macos_system_root_symlink(_path: &Path) -> bool {
    false
}

fn has_symlink_ancestor(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let mut cur = PathBuf::new();
    for comp in parent.components() {
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() && !is_macos_system_root_symlink(&cur) {
                            return true;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
    false
}

fn check_protected_root_target(
    clean_target: &Path,
    scan_root: &str,
    verb: &str,
) -> Result<(), String> {
    let comps: Vec<Component<'_>> = clean_target.components().collect();
    if clean_target == Path::new("/")
        || (comps.len() <= 1 && matches!(comps.first(), Some(Component::RootDir)))
    {
        return Err(format!(
            "refusing to {verb} filesystem root: {}",
            clean_target.display()
        ));
    }
    if comps.len() == 2
        && matches!(comps[0], Component::RootDir)
        && let Component::Normal(vol) = comps[1]
        && is_volume_dir_name(vol.to_string_lossy().as_bytes())
    {
        return Err(format!(
            "refusing to {verb} volume root: {}",
            clean_target.display()
        ));
    }
    if comps.len() == 3
        && matches!(comps[0], Component::RootDir)
        && let Component::Normal(vol) = comps[1]
        && is_volume_dir_name(vol.to_string_lossy().as_bytes())
    {
        return Err(format!(
            "refusing to {verb} DSM shared folder root: {}",
            clean_target.display()
        ));
    }
    if !scan_root.trim().is_empty() {
        let clean_root = lexical_clean(Path::new(scan_root));
        if clean_target == clean_root {
            return Err(format!(
                "refusing to {verb} scan root itself: {}",
                clean_target.display()
            ));
        }
        if let (Ok(ct), Ok(cr)) = (
            fs::canonicalize(clean_target),
            fs::canonicalize(&clean_root),
        ) && ct == cr
        {
            return Err(format!(
                "refusing to {verb} scan root itself: {}",
                clean_target.display()
            ));
        }
    }
    Ok(())
}

struct ValidatedKeeper {
    clean_path: PathBuf,
    canonical_path: PathBuf,
    meta: fs::Metadata,
    virtual_entry: Option<(String, u64)>,
}

impl ValidatedKeeper {
    fn is_virtual(&self) -> bool {
        self.virtual_entry.is_some()
    }
}

/// Validates request-level invariants shared by `plan_remediation` and `execute_remediation`.
fn validate_request_operations(req: &RemediationRequest) -> Result<Vec<ValidatedKeeper>, String> {
    let mut keepers = Vec::with_capacity(req.operations.len());
    for op in &req.operations {
        if op.keeper_path.trim().is_empty() {
            return Err(format!("group {} has empty keeper_path", op.group_id));
        }
        if is_dsm_forbidden_path(&op.keeper_path) {
            return Err(format!(
                "refusing protected DSM system/snapshot keeper path: {}",
                op.keeper_path
            ));
        }
        let clean_keeper = lexical_clean(Path::new(&op.keeper_path));
        match fs::symlink_metadata(&clean_keeper) {
            Ok(keeper_meta) => {
                if has_symlink_ancestor(&clean_keeper) {
                    return Err(format!(
                        "refusing keeper path with symlinked ancestor directory: {}",
                        clean_keeper.display()
                    ));
                }
                if keeper_meta.file_type().is_symlink() {
                    return Err(format!(
                        "refusing symlink keeper path: {}",
                        clean_keeper.display()
                    ));
                }
                if !keeper_meta.is_file() && !keeper_meta.is_dir() {
                    return Err(format!(
                        "keeper path is neither regular file nor directory: {}",
                        clean_keeper.display()
                    ));
                }
                let canonical_path =
                    fs::canonicalize(&clean_keeper).unwrap_or_else(|_| clean_keeper.clone());
                keepers.push(ValidatedKeeper {
                    clean_path: clean_keeper,
                    canonical_path,
                    meta: keeper_meta,
                    virtual_entry: None,
                });
            }
            Err(orig_err) => {
                if let Some((container_raw, entry_name)) = op.keeper_path.split_once("::")
                    && !container_raw.trim().is_empty()
                {
                    if entry_name.trim().is_empty() {
                        return Err(format!(
                            "virtual archive keeper missing entry name: {}",
                            op.keeper_path
                        ));
                    }
                    if is_dsm_forbidden_path(container_raw) {
                        return Err(format!(
                            "refusing protected DSM system/snapshot keeper path: {}",
                            op.keeper_path
                        ));
                    }
                    let clean_container = lexical_clean(Path::new(container_raw));
                    if !crate::archive::is_archive_extension(&clean_container) {
                        return Err(format!(
                            "virtual keeper container does not have a supported archive extension: {}",
                            clean_container.display()
                        ));
                    }
                    if has_symlink_ancestor(&clean_container) {
                        return Err(format!(
                            "refusing keeper archive container with symlinked ancestor directory: {}",
                            clean_container.display()
                        ));
                    }
                    let container_meta = fs::symlink_metadata(&clean_container).map_err(|e| {
                        format!("keeper path unavailable ({}): {e}", clean_keeper.display())
                    })?;
                    if container_meta.file_type().is_symlink() {
                        return Err(format!(
                            "refusing symlink keeper path: {}",
                            clean_container.display()
                        ));
                    }
                    if !container_meta.is_file() {
                        return Err(format!(
                            "keeper archive container is not a regular file: {}",
                            clean_container.display()
                        ));
                    }
                    let (entry_size, _entry_crc) =
                        crate::archive::lookup_archive_entry(&clean_container, entry_name)?;
                    let canonical_path = fs::canonicalize(&clean_container)
                        .unwrap_or_else(|_| clean_container.clone());
                    keepers.push(ValidatedKeeper {
                        clean_path: clean_container,
                        canonical_path,
                        meta: container_meta,
                        virtual_entry: Some((entry_name.to_string(), entry_size)),
                    });
                } else {
                    return Err(format!(
                        "keeper path unavailable ({}): {orig_err}",
                        clean_keeper.display()
                    ));
                }
            }
        }
    }

    let mut seen_targets = HashSet::new();
    for (op, op_keeper) in req.operations.iter().zip(keepers.iter()) {
        for target in &op.target_paths {
            if target.trim().is_empty() {
                return Err(format!("group {} contains empty target path", op.group_id));
            }
            if target.contains("::") && fs::symlink_metadata(Path::new(target)).is_err() {
                return Err(format!(
                    "cannot directly remediate virtual archive entry: {target}"
                ));
            }
            if is_dsm_forbidden_path(target) {
                return Err(format!(
                    "refusing protected DSM system/snapshot target path: {target}"
                ));
            }
            let clean_target = lexical_clean(Path::new(target));
            if has_symlink_ancestor(&clean_target) {
                return Err(format!(
                    "refusing target path with symlinked ancestor directory: {}",
                    clean_target.display()
                ));
            }
            if req.action == RemediationAction::Delete {
                check_protected_root_target(&clean_target, &req.scan_root, "delete")?;
            }
            let canon_target =
                fs::canonicalize(&clean_target).unwrap_or_else(|_| clean_target.clone());
            if !seen_targets.insert(canon_target.clone()) {
                return Err(format!(
                    "duplicate target path across operations: {}",
                    clean_target.display()
                ));
            }
            for keeper in &keepers {
                let canon_keeper = &keeper.canonical_path;
                if canon_target == *canon_keeper {
                    return Err(format!(
                        "target_paths must not include keeper_path ({})",
                        keeper.clean_path.display()
                    ));
                }
                if canon_keeper.starts_with(&canon_target) {
                    return Err(format!(
                        "target path {} is an ancestor of keeper_path {}",
                        clean_target.display(),
                        keeper.clean_path.display()
                    ));
                }
                if canon_target.starts_with(canon_keeper) {
                    return Err(format!(
                        "target path {} is nested inside keeper_path {}",
                        clean_target.display(),
                        keeper.clean_path.display()
                    ));
                }
            }
            if matches!(
                req.action,
                RemediationAction::Delete | RemediationAction::Recycle
            ) && !op_keeper.is_virtual()
                && let Ok(t_meta) = fs::symlink_metadata(&clean_target)
                && !t_meta.file_type().is_symlink()
                && !t_meta.is_dir()
            {
                let same_ino = meta_dev(&op_keeper.meta) == meta_dev(&t_meta)
                    && meta_ino(&op_keeper.meta) == meta_ino(&t_meta)
                    && meta_ino(&op_keeper.meta) != 0;
                if same_ino && (meta_nlink(&t_meta) <= 1 || meta_nlink(&op_keeper.meta) <= 1) {
                    return Err(format!(
                        "refusing to {}: target {} shares sole inode (nlink <= 1) with keeper {}",
                        req.action.as_str(),
                        clean_target.display(),
                        op_keeper.clean_path.display()
                    ));
                }
            }
        }
    }

    Ok(keepers)
}

#[derive(Debug)]
struct RecycleTargetLocation {
    recycle_root: PathBuf,
    rel_path: PathBuf,
    is_dsm_share: bool,
}

fn resolve_recycle_location(
    clean_target: &Path,
    clean_keeper: &Path,
    scan_root: &str,
) -> Result<RecycleTargetLocation, String> {
    let comps: Vec<Component<'_>> = clean_target.components().collect();
    if comps.len() >= 3
        && matches!(comps[0], Component::RootDir)
        && let Component::Normal(vol) = comps[1]
        && is_volume_dir_name(vol.to_string_lossy().as_bytes())
        && let Component::Normal(share) = comps[2]
    {
        if comps.len() == 3 {
            return Err(format!(
                "refusing to recycle DSM shared folder root: {}",
                clean_target.display()
            ));
        }
        let mut recycle_root = PathBuf::from("/");
        recycle_root.push(vol);
        recycle_root.push(share);
        recycle_root.push("#recycle");

        let mut rel_path = PathBuf::new();
        for comp in &comps[3..] {
            rel_path.push(comp.as_os_str());
        }
        return Ok(RecycleTargetLocation {
            recycle_root,
            rel_path,
            is_dsm_share: true,
        });
    }

    if !scan_root.trim().is_empty() {
        let clean_root = lexical_clean(Path::new(scan_root));
        if clean_target == clean_root {
            return Err(format!(
                "refusing to recycle scan root itself: {}",
                clean_target.display()
            ));
        }
        if let Ok(rel) = clean_target.strip_prefix(&clean_root)
            && !rel.as_os_str().is_empty()
        {
            return Ok(RecycleTargetLocation {
                recycle_root: clean_root.join("#recycle"),
                rel_path: rel.to_path_buf(),
                is_dsm_share: false,
            });
        }
    }

    if let Some(ancestor) = common_ancestor(clean_keeper, clean_target)
        && ancestor != Path::new("/")
        && let Ok(rel) = clean_target.strip_prefix(&ancestor)
        && !rel.as_os_str().is_empty()
    {
        return Ok(RecycleTargetLocation {
            recycle_root: ancestor.join("#recycle"),
            rel_path: rel.to_path_buf(),
            is_dsm_share: false,
        });
    }

    let parent = clean_target.parent().ok_or_else(|| {
        format!(
            "cannot resolve recycle directory for {}",
            clean_target.display()
        )
    })?;
    let name = clean_target.file_name().ok_or_else(|| {
        format!(
            "cannot resolve file name for recycle target {}",
            clean_target.display()
        )
    })?;
    Ok(RecycleTargetLocation {
        recycle_root: parent.join("#recycle"),
        rel_path: PathBuf::from(name),
        is_dsm_share: false,
    })
}

fn common_ancestor(a: &Path, b: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut matched = false;
    for (ca, cb) in a.components().zip(b.components()) {
        if ca == cb {
            out.push(ca.as_os_str());
            matched = true;
        } else {
            break;
        }
    }
    matched.then_some(out)
}

fn resolve_collision_free_dest(
    recycle_root: &Path,
    rel_path: &Path,
    reserved: &HashSet<PathBuf>,
) -> PathBuf {
    let base = recycle_root.join(rel_path);
    if fs::symlink_metadata(&base).is_err() && !reserved.contains(&base) {
        return base;
    }

    let ts = now_unix_secs();
    let parent = base.parent().unwrap_or(recycle_root);
    let file_name = base
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_string());

    let ts_candidate = parent.join(format!("{file_name}.{ts}"));
    if fs::symlink_metadata(&ts_candidate).is_err() && !reserved.contains(&ts_candidate) {
        return ts_candidate;
    }

    let mut idx = 1u64;
    loop {
        let candidate = parent.join(format!("{file_name}.{ts}.{idx}"));
        if fs::symlink_metadata(&candidate).is_err() && !reserved.contains(&candidate) {
            return candidate;
        }
        idx += 1;
    }
}

fn collect_dir_user_files(root: &Path) -> Result<BTreeMap<PathBuf, fs::Metadata>, String> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("failed to iterate directory {}: {e}", dir.display()))?;
            let path = entry.path();
            let name = entry.file_name();
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "directory contains symlink {}: refusing unsafe folder remediation",
                    path.display()
                ));
            }
            if meta.is_dir() {
                if is_eadir_os(&name) {
                    continue;
                }
                stack.push(path);
            } else if meta.is_file() {
                let rel = path.strip_prefix(root).map_err(|e| {
                    format!(
                        "failed to compute relative path for {}: {e}",
                        path.display()
                    )
                })?;
                files.insert(rel.to_path_buf(), meta);
            } else {
                return Err(format!(
                    "directory contains non-regular entry {}: refusing unsafe folder remediation",
                    path.display()
                ));
            }
        }
    }
    Ok(files)
}

fn inspect_extents_or_fallback(
    platform: &dyn PlatformOps,
    path: &Path,
    logical_size: u64,
) -> ExtentSummary {
    platform
        .inspect_extents(path, logical_size)
        .unwrap_or(ExtentSummary {
            first_lba: 0,
            physical_non_shared: logical_size,
            shared_bytes: 0,
            extent_digest: None,
        })
}

struct TargetEvaluation {
    dest_path: Option<String>,
    eligible: bool,
    is_skip: bool,
    reason: Option<String>,
    warning: Option<String>,
    apparent_bytes: u64,
    physical_freed_bytes: u64,
    pinned_bytes: u64,
    is_dir: bool,
}

#[allow(clippy::too_many_arguments)]
fn is_cross_filesystem(
    action: RemediationAction,
    platform: &dyn PlatformOps,
    k_dev: u64,
    k_path: &Path,
    t_dev: u64,
    t_path: &Path,
) -> bool {
    if action == RemediationAction::Reflink {
        platform.pool_for_dev(k_dev, k_path).id != platform.pool_for_dev(t_dev, t_path).id
    } else {
        k_dev != t_dev
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_target<F>(
    req: &RemediationRequest,
    platform: &dyn PlatformOps,
    clean_keeper: &Path,
    keeper_meta: &fs::Metadata,
    virtual_entry: Option<&(String, u64)>,
    clean_target: &Path,
    reserved_dests: &mut HashSet<PathBuf>,
    dev_of: &F,
) -> TargetEvaluation
where
    F: Fn(&Path, &fs::Metadata) -> u64,
{
    let keeper_is_virtual = virtual_entry.is_some();
    let target_meta = match fs::symlink_metadata(clean_target) {
        Ok(m) => m,
        Err(e) => {
            return TargetEvaluation {
                dest_path: None,
                eligible: false,
                is_skip: false,
                reason: Some(format!("target missing or unreadable: {e}")),
                warning: None,
                apparent_bytes: 0,
                physical_freed_bytes: 0,
                pinned_bytes: 0,
                is_dir: !keeper_is_virtual && keeper_meta.is_dir(),
            };
        }
    };

    if target_meta.file_type().is_symlink() {
        return TargetEvaluation {
            dest_path: None,
            eligible: false,
            is_skip: false,
            reason: Some("refusing to remediate symlink target".to_string()),
            warning: None,
            apparent_bytes: 0,
            physical_freed_bytes: 0,
            pinned_bytes: 0,
            is_dir: false,
        };
    }

    let keeper_is_dir = !keeper_is_virtual && keeper_meta.is_dir();
    if keeper_is_dir != target_meta.is_dir() {
        return TargetEvaluation {
            dest_path: None,
            eligible: false,
            is_skip: false,
            reason: Some("keeper and target type mismatch (file vs directory)".to_string()),
            warning: None,
            apparent_bytes: 0,
            physical_freed_bytes: 0,
            pinned_bytes: 0,
            is_dir: target_meta.is_dir(),
        };
    }

    let is_dir = target_meta.is_dir();

    // Compute logical size + FIEMAP breakdown first so even skipped items report accurate apparent_bytes.
    let (
        apparent_bytes,
        raw_non_shared,
        raw_pinned,
        already_hardlinked,
        already_reflinked,
        cross_dev,
        mismatch_err,
    ) = if !is_dir {
        let t_size = target_meta.len();
        if let Some((_, entry_size)) = virtual_entry {
            if t_size != *entry_size {
                (
                    t_size,
                    0,
                    0,
                    false,
                    false,
                    false,
                    Some(format!(
                        "target size ({t_size}) differs from virtual archive keeper entry ({entry_size})"
                    )),
                )
            } else {
                let t_ext = inspect_extents_or_fallback(platform, clean_target, t_size);
                let non_shared = t_ext.physical_non_shared.min(t_size);
                let pinned = t_ext.shared_bytes.min(t_size);
                (t_size, non_shared, pinned, false, false, false, None)
            }
        } else if t_size != keeper_meta.len() {
            (
                t_size,
                0,
                0,
                false,
                false,
                false,
                Some("target size differs from keeper".to_string()),
            )
        } else {
            let k_dev = dev_of(clean_keeper, keeper_meta);
            let t_dev = dev_of(clean_target, &target_meta);
            let same_dev = k_dev == t_dev;
            let cross_dev = is_cross_filesystem(
                req.action,
                platform,
                k_dev,
                clean_keeper,
                t_dev,
                clean_target,
            );
            let same_ino = same_dev
                && meta_ino(keeper_meta) == meta_ino(&target_meta)
                && meta_ino(keeper_meta) != 0;
            let sole_keeper_err = if same_ino
                && matches!(
                    req.action,
                    RemediationAction::Delete | RemediationAction::Recycle
                )
                && (meta_nlink(&target_meta) <= 1 || meta_nlink(keeper_meta) <= 1)
            {
                Some(format!(
                    "refusing to {}: target shares sole inode (nlink <= 1) with keeper",
                    req.action.as_str()
                ))
            } else {
                None
            };
            let t_ext = inspect_extents_or_fallback(platform, clean_target, t_size);
            let non_shared = if same_ino {
                0
            } else {
                t_ext.physical_non_shared.min(t_size)
            };
            let pinned = t_ext.shared_bytes.min(t_size);
            let already_reflinked = if req.action == RemediationAction::Reflink && t_size > 0 {
                let k_ext = inspect_extents_or_fallback(platform, clean_keeper, keeper_meta.len());
                k_ext.extent_digest.is_some()
                    && k_ext.extent_digest == t_ext.extent_digest
                    && t_ext.shared_bytes >= t_size
            } else {
                false
            };
            (
                t_size,
                non_shared,
                pinned,
                same_ino,
                already_reflinked,
                cross_dev,
                sole_keeper_err,
            )
        }
    } else {
        let keeper_files = match collect_dir_user_files(clean_keeper) {
            Ok(f) => f,
            Err(e) => {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: false,
                    reason: Some(e),
                    warning: None,
                    apparent_bytes: 0,
                    physical_freed_bytes: 0,
                    pinned_bytes: 0,
                    is_dir: true,
                };
            }
        };
        let target_files = match collect_dir_user_files(clean_target) {
            Ok(f) => f,
            Err(e) => {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: false,
                    reason: Some(e),
                    warning: None,
                    apparent_bytes: 0,
                    physical_freed_bytes: 0,
                    pinned_bytes: 0,
                    is_dir: true,
                };
            }
        };

        let mut total_size = 0u64;
        let mut total_non_shared = 0u64;
        let mut total_pinned = 0u64;
        let mut all_same_ino = !target_files.is_empty();
        let mut all_reflinked = !target_files.is_empty();
        let mut saw_non_zero = false;
        let k_root_dev = dev_of(clean_keeper, keeper_meta);
        let t_root_dev = dev_of(clean_target, &target_meta);
        let mut cross_dev = is_cross_filesystem(
            req.action,
            platform,
            k_root_dev,
            clean_keeper,
            t_root_dev,
            clean_target,
        );
        let mut err_msg: Option<String> = if keeper_files.len() != target_files.len() {
            Some("folder file count differs from keeper".to_string())
        } else {
            None
        };

        for (rel, t_meta) in &target_files {
            let t_size = t_meta.len();
            total_size = total_size.saturating_add(t_size);
            let Some(k_meta) = keeper_files.get(rel) else {
                if err_msg.is_none() {
                    err_msg = Some(format!("folder file {} missing from keeper", rel.display()));
                }
                continue;
            };
            if k_meta.len() != t_size {
                if err_msg.is_none() {
                    err_msg = Some(format!(
                        "folder file {} size differs from keeper",
                        rel.display()
                    ));
                }
                continue;
            }
            let k_file = clean_keeper.join(rel);
            let t_file = clean_target.join(rel);
            let k_dev = dev_of(&k_file, k_meta);
            let t_dev = dev_of(&t_file, t_meta);
            if is_cross_filesystem(req.action, platform, k_dev, &k_file, t_dev, &t_file) {
                cross_dev = true;
            }
            let same_ino =
                k_dev == t_dev && meta_ino(k_meta) == meta_ino(t_meta) && meta_ino(k_meta) != 0;
            if !same_ino {
                all_same_ino = false;
            }
            let t_ext = inspect_extents_or_fallback(platform, &t_file, t_size);
            if !same_ino {
                total_non_shared =
                    total_non_shared.saturating_add(t_ext.physical_non_shared.min(t_size));
            }
            total_pinned = total_pinned.saturating_add(t_ext.shared_bytes.min(t_size));

            if t_size > 0 {
                saw_non_zero = true;
                if req.action == RemediationAction::Reflink {
                    let k_ext = inspect_extents_or_fallback(platform, &k_file, k_meta.len());
                    if k_ext.extent_digest.is_none()
                        || k_ext.extent_digest != t_ext.extent_digest
                        || t_ext.shared_bytes < t_size
                    {
                        all_reflinked = false;
                    }
                } else {
                    all_reflinked = false;
                }
            }
        }
        if !saw_non_zero {
            all_reflinked = false;
        }
        (
            total_size,
            total_non_shared,
            total_pinned,
            all_same_ino,
            all_reflinked,
            cross_dev,
            err_msg,
        )
    };

    if let Some(err) = mismatch_err {
        return TargetEvaluation {
            dest_path: None,
            eligible: false,
            is_skip: false,
            reason: Some(err),
            warning: None,
            apparent_bytes,
            physical_freed_bytes: 0,
            pinned_bytes: raw_pinned,
            is_dir,
        };
    }

    match req.action {
        RemediationAction::Recycle => {
            if has_recycle_component(clean_target) {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: true,
                    reason: Some("target is already in #recycle".to_string()),
                    warning: None,
                    apparent_bytes,
                    physical_freed_bytes: 0,
                    pinned_bytes: raw_pinned,
                    is_dir,
                };
            }
            let loc = match resolve_recycle_location(clean_target, clean_keeper, &req.scan_root) {
                Ok(l) => l,
                Err(e) => {
                    return TargetEvaluation {
                        dest_path: None,
                        eligible: false,
                        is_skip: false,
                        reason: Some(e),
                        warning: None,
                        apparent_bytes,
                        physical_freed_bytes: 0,
                        pinned_bytes: raw_pinned,
                        is_dir,
                    };
                }
            };
            match check_real_dir_if_exists(&loc.recycle_root) {
                Err(msg) => {
                    return TargetEvaluation {
                        dest_path: None,
                        eligible: false,
                        is_skip: false,
                        reason: Some(msg),
                        warning: None,
                        apparent_bytes,
                        physical_freed_bytes: 0,
                        pinned_bytes: raw_pinned,
                        is_dir,
                    };
                }
                Ok(exists) if loc.is_dsm_share && !exists && !req.create_recycle_if_missing => {
                    let msg = format!(
                        "DSM Recycle Bin not enabled at {} (enable Recycle Bin in DSM Control Panel or set create_recycle_if_missing)",
                        loc.recycle_root.display()
                    );
                    return TargetEvaluation {
                        dest_path: None,
                        eligible: false,
                        is_skip: true,
                        reason: Some(msg.clone()),
                        warning: Some(msg),
                        apparent_bytes,
                        physical_freed_bytes: 0,
                        pinned_bytes: raw_pinned,
                        is_dir,
                    };
                }
                Ok(_) => {}
            }
            let dest =
                resolve_collision_free_dest(&loc.recycle_root, &loc.rel_path, reserved_dests);
            reserved_dests.insert(dest.clone());
            let warning = if raw_pinned > 0 {
                Some(format!(
                    "{} shares {} bytes with snapshots/versions; those blocks stay pinned until snapshots expire",
                    clean_target.display(),
                    raw_pinned
                ))
            } else {
                None
            };
            TargetEvaluation {
                dest_path: Some(dest.to_string_lossy().into_owned()),
                eligible: true,
                is_skip: false,
                reason: None,
                warning,
                apparent_bytes,
                physical_freed_bytes: raw_non_shared,
                pinned_bytes: raw_pinned,
                is_dir,
            }
        }
        RemediationAction::Delete => {
            let warning = if raw_pinned > 0 {
                Some(format!(
                    "{} shares {} bytes with snapshots/versions; those blocks stay pinned until snapshots expire",
                    clean_target.display(),
                    raw_pinned
                ))
            } else {
                None
            };
            TargetEvaluation {
                dest_path: None,
                eligible: true,
                is_skip: false,
                reason: None,
                warning,
                apparent_bytes,
                physical_freed_bytes: raw_non_shared,
                pinned_bytes: raw_pinned,
                is_dir,
            }
        }
        RemediationAction::Hardlink => {
            if keeper_is_virtual {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: true,
                    reason: Some(
                        "cannot hardlink against virtual archive entry keeper".to_string(),
                    ),
                    warning: None,
                    apparent_bytes,
                    physical_freed_bytes: 0,
                    pinned_bytes: raw_pinned,
                    is_dir,
                };
            }
            if cross_dev {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: true,
                    reason: Some("cross-filesystem target (EXDEV)".to_string()),
                    warning: None,
                    apparent_bytes,
                    physical_freed_bytes: 0,
                    pinned_bytes: raw_pinned,
                    is_dir,
                };
            }
            if already_hardlinked {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: true,
                    reason: Some("already hardlinked to keeper".to_string()),
                    warning: None,
                    apparent_bytes,
                    physical_freed_bytes: 0,
                    pinned_bytes: raw_pinned,
                    is_dir,
                };
            }
            TargetEvaluation {
                dest_path: None,
                eligible: true,
                is_skip: false,
                reason: None,
                warning: None,
                apparent_bytes,
                physical_freed_bytes: raw_non_shared,
                pinned_bytes: raw_pinned,
                is_dir,
            }
        }
        RemediationAction::Reflink => {
            if keeper_is_virtual {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: true,
                    reason: Some("cannot reflink against virtual archive entry keeper".to_string()),
                    warning: None,
                    apparent_bytes,
                    physical_freed_bytes: 0,
                    pinned_bytes: raw_pinned,
                    is_dir,
                };
            }
            if cross_dev {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: true,
                    reason: Some("cross-filesystem target (EXDEV)".to_string()),
                    warning: None,
                    apparent_bytes,
                    physical_freed_bytes: 0,
                    pinned_bytes: raw_pinned,
                    is_dir,
                };
            }
            if already_hardlinked {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: true,
                    reason: Some("already hardlinked to keeper".to_string()),
                    warning: None,
                    apparent_bytes,
                    physical_freed_bytes: 0,
                    pinned_bytes: raw_pinned,
                    is_dir,
                };
            }
            if already_reflinked {
                return TargetEvaluation {
                    dest_path: None,
                    eligible: false,
                    is_skip: true,
                    reason: Some("already reflinked".to_string()),
                    warning: None,
                    apparent_bytes,
                    physical_freed_bytes: 0,
                    pinned_bytes: raw_pinned,
                    is_dir,
                };
            }
            TargetEvaluation {
                dest_path: None,
                eligible: true,
                is_skip: false,
                reason: None,
                warning: None,
                apparent_bytes,
                physical_freed_bytes: raw_non_shared,
                pinned_bytes: raw_pinned,
                is_dir,
            }
        }
    }
}

/// Computes a dry-run remediation plan with `FIEMAP` True Space Freed accounting.
pub fn plan_remediation(
    req: &RemediationRequest,
    platform: &dyn PlatformOps,
) -> Result<RemediationPlan, String> {
    plan_remediation_with_dev(req, platform, &|_, meta| meta_dev(meta))
}

fn plan_remediation_with_dev<F>(
    req: &RemediationRequest,
    platform: &dyn PlatformOps,
    dev_of: &F,
) -> Result<RemediationPlan, String>
where
    F: Fn(&Path, &fs::Metadata) -> u64,
{
    let keepers = validate_request_operations(req)?;

    let mut plan = RemediationPlan {
        action: req.action,
        apparent_bytes: 0,
        physical_freed_bytes: 0,
        pinned_bytes: 0,
        eligible_count: 0,
        warnings: Vec::new(),
        items: Vec::new(),
    };
    let mut seen_warnings = HashSet::new();

    if req.action == RemediationAction::Delete && !req.confirm_permanent {
        let msg = "Permanent delete is irreversible; confirm_permanent = true is required before execution.".to_string();
        seen_warnings.insert(msg.clone());
        plan.warnings.push(msg);
    }

    let mut reserved_dests = HashSet::new();

    for (op, keeper) in req.operations.iter().zip(keepers.iter()) {
        for raw_target in &op.target_paths {
            let clean_target = lexical_clean(Path::new(raw_target));
            let eval = evaluate_target(
                req,
                platform,
                &keeper.clean_path,
                &keeper.meta,
                keeper.virtual_entry.as_ref(),
                &clean_target,
                &mut reserved_dests,
                dev_of,
            );
            if let Some(w) = eval.warning
                && seen_warnings.insert(w.clone())
            {
                plan.warnings.push(w);
            }
            if eval.eligible {
                plan.eligible_count += 1;
                plan.apparent_bytes = plan.apparent_bytes.saturating_add(eval.apparent_bytes);
                plan.physical_freed_bytes = plan
                    .physical_freed_bytes
                    .saturating_add(eval.physical_freed_bytes);
                plan.pinned_bytes = plan.pinned_bytes.saturating_add(eval.pinned_bytes);
            }
            plan.items.push(PlannedItem {
                group_id: op.group_id.clone(),
                keeper_path: op.keeper_path.clone(),
                target_path: raw_target.clone(),
                dest_path: eval.dest_path,
                eligible: eval.eligible,
                reason: eval.reason,
                apparent_bytes: eval.apparent_bytes,
                physical_freed_bytes: eval.physical_freed_bytes,
                pinned_bytes: eval.pinned_bytes,
            });
        }
    }

    Ok(plan)
}

/// Executes (or simulates when `dry_run = true`) a remediation request and appends journal rows.
pub fn execute_remediation(
    req: &RemediationRequest,
    platform: &dyn PlatformOps,
    db: Option<&Database>,
) -> Result<RemediationOutcome, String> {
    execute_remediation_with_dev(req, platform, db, &|_, meta| meta_dev(meta))
}

fn execute_remediation_with_dev<F>(
    req: &RemediationRequest,
    platform: &dyn PlatformOps,
    db: Option<&Database>,
    dev_of: &F,
) -> Result<RemediationOutcome, String>
where
    F: Fn(&Path, &fs::Metadata) -> u64,
{
    if req.action == RemediationAction::Delete && !req.confirm_permanent {
        return Err("permanent delete requires confirm_permanent = true".to_string());
    }

    let keepers = validate_request_operations(req)?;

    // Upfront DSM #recycle pre-check before mutating anything on disk.
    if req.action == RemediationAction::Recycle && !req.dry_run && !req.create_recycle_if_missing {
        for (op, keeper) in req.operations.iter().zip(keepers.iter()) {
            for raw_target in &op.target_paths {
                let clean_target = lexical_clean(Path::new(raw_target));
                if has_recycle_component(&clean_target) {
                    continue;
                }
                if let Ok(loc) =
                    resolve_recycle_location(&clean_target, &keeper.clean_path, &req.scan_root)
                    && loc.is_dsm_share
                    && !check_real_dir_if_exists(&loc.recycle_root)?
                {
                    return Err(format!(
                        "DSM Recycle Bin not enabled at {} (enable Recycle Bin in DSM Control Panel or set create_recycle_if_missing = true)",
                        loc.recycle_root.display()
                    ));
                }
            }
        }
    }

    let mut outcome = RemediationOutcome {
        dry_run: req.dry_run,
        succeeded: 0,
        failed: 0,
        apparent_bytes: 0,
        physical_freed_bytes: 0,
        results: Vec::new(),
    };
    let mut dry_reserved_dests = HashSet::new();

    for (op, keeper) in req.operations.iter().zip(keepers.iter()) {
        for raw_target in &op.target_paths {
            let clean_target = lexical_clean(Path::new(raw_target));
            let eval = evaluate_target(
                req,
                platform,
                &keeper.clean_path,
                &keeper.meta,
                keeper.virtual_entry.as_ref(),
                &clean_target,
                &mut dry_reserved_dests,
                dev_of,
            );

            if req.dry_run {
                let (succeeded, skipped, status, error, freed) = if eval.eligible {
                    outcome.succeeded += 1;
                    outcome.apparent_bytes =
                        outcome.apparent_bytes.saturating_add(eval.apparent_bytes);
                    outcome.physical_freed_bytes = outcome
                        .physical_freed_bytes
                        .saturating_add(eval.physical_freed_bytes);
                    (true, false, "dry_run", None, eval.physical_freed_bytes)
                } else {
                    (false, true, "skipped", eval.reason.clone(), 0)
                };

                record_journal(
                    db,
                    req.action,
                    true,
                    &op.group_id,
                    &op.keeper_path,
                    raw_target,
                    eval.dest_path.as_deref(),
                    eval.apparent_bytes,
                    freed,
                    status,
                    error.as_deref(),
                )?;

                outcome.results.push(ItemOutcome {
                    group_id: op.group_id.clone(),
                    keeper_path: op.keeper_path.clone(),
                    target_path: raw_target.clone(),
                    dest_path: eval.dest_path,
                    succeeded,
                    skipped,
                    apparent_bytes: eval.apparent_bytes,
                    physical_freed_bytes: freed,
                    error,
                });
                continue;
            }

            // Live execution path (`!req.dry_run`).
            if !eval.eligible {
                let status = if eval.is_skip { "skipped" } else { "failed" };
                if !eval.is_skip {
                    outcome.failed += 1;
                }
                record_journal(
                    db,
                    req.action,
                    false,
                    &op.group_id,
                    &op.keeper_path,
                    raw_target,
                    None,
                    eval.apparent_bytes,
                    0,
                    status,
                    eval.reason.as_deref(),
                )?;
                outcome.results.push(ItemOutcome {
                    group_id: op.group_id.clone(),
                    keeper_path: op.keeper_path.clone(),
                    target_path: raw_target.clone(),
                    dest_path: None,
                    succeeded: false,
                    skipped: eval.is_skip,
                    apparent_bytes: eval.apparent_bytes,
                    physical_freed_bytes: 0,
                    error: eval.reason,
                });
                continue;
            }

            let exec_res = execute_single_item(
                req,
                platform,
                &keeper.clean_path,
                keeper.virtual_entry.as_ref(),
                &clean_target,
                eval.is_dir,
            );

            match exec_res {
                Ok(dest_path) => {
                    outcome.succeeded += 1;
                    outcome.apparent_bytes =
                        outcome.apparent_bytes.saturating_add(eval.apparent_bytes);
                    outcome.physical_freed_bytes = outcome
                        .physical_freed_bytes
                        .saturating_add(eval.physical_freed_bytes);
                    record_journal(
                        db,
                        req.action,
                        false,
                        &op.group_id,
                        &op.keeper_path,
                        raw_target,
                        dest_path.as_deref(),
                        eval.apparent_bytes,
                        eval.physical_freed_bytes,
                        "succeeded",
                        None,
                    )?;
                    outcome.results.push(ItemOutcome {
                        group_id: op.group_id.clone(),
                        keeper_path: op.keeper_path.clone(),
                        target_path: raw_target.clone(),
                        dest_path,
                        succeeded: true,
                        skipped: false,
                        apparent_bytes: eval.apparent_bytes,
                        physical_freed_bytes: eval.physical_freed_bytes,
                        error: None,
                    });
                }
                Err(err) => {
                    outcome.failed += 1;
                    record_journal(
                        db,
                        req.action,
                        false,
                        &op.group_id,
                        &op.keeper_path,
                        raw_target,
                        None,
                        eval.apparent_bytes,
                        0,
                        "failed",
                        Some(&err),
                    )?;
                    outcome.results.push(ItemOutcome {
                        group_id: op.group_id.clone(),
                        keeper_path: op.keeper_path.clone(),
                        target_path: raw_target.clone(),
                        dest_path: None,
                        succeeded: false,
                        skipped: false,
                        apparent_bytes: eval.apparent_bytes,
                        physical_freed_bytes: 0,
                        error: Some(err),
                    });
                }
            }
        }
    }

    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn record_journal(
    db: Option<&Database>,
    action: RemediationAction,
    dry_run: bool,
    group_id: &str,
    keeper_path: &str,
    target_path: &str,
    dest_path: Option<&str>,
    logical_bytes: u64,
    physical_freed_bytes: u64,
    status: &str,
    error: Option<&str>,
) -> Result<(), String> {
    let Some(db) = db else {
        return Ok(());
    };
    let entry = JournalEntry {
        id: None,
        created_at: now_rfc3339(),
        action: action.as_str().to_string(),
        dry_run,
        group_id: group_id.to_string(),
        keeper_path: keeper_path.to_string(),
        target_path: target_path.to_string(),
        dest_path: dest_path.map(str::to_string),
        logical_bytes,
        physical_freed_bytes,
        status: status.to_string(),
        error: error.map(str::to_string),
    };
    db.append_journal(&entry)
        .map(|_| ())
        .map_err(|e| format!("failed to write remediation journal: {e}"))
}

fn blake3_file(path: &Path) -> io::Result<blake3::Hash> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; HASH_BUF_SIZE];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

fn verify_file_pair_matches(keeper_file: &Path, target_file: &Path) -> Result<u64, String> {
    let k_meta = fs::symlink_metadata(keeper_file).map_err(|e| {
        format!(
            "keeper file unavailable before mutation ({}): {e}",
            keeper_file.display()
        )
    })?;
    if k_meta.file_type().is_symlink() || !k_meta.is_file() {
        return Err(format!(
            "keeper is not a regular file: {}",
            keeper_file.display()
        ));
    }
    let t_meta = fs::symlink_metadata(target_file).map_err(|e| {
        format!(
            "target file unavailable before mutation ({}): {e}",
            target_file.display()
        )
    })?;
    if t_meta.file_type().is_symlink() || !t_meta.is_file() {
        return Err(format!(
            "target is not a regular file: {}",
            target_file.display()
        ));
    }
    if k_meta.len() != t_meta.len() {
        return Err(format!(
            "size mismatch right before mutation ({} vs {})",
            keeper_file.display(),
            target_file.display()
        ));
    }
    let same_inode = meta_dev(&k_meta) == meta_dev(&t_meta)
        && meta_ino(&k_meta) == meta_ino(&t_meta)
        && meta_ino(&k_meta) != 0;
    if !same_inode {
        let k_hash = blake3_file(keeper_file)
            .map_err(|e| format!("failed reading keeper {}: {e}", keeper_file.display()))?;
        let t_hash = blake3_file(target_file)
            .map_err(|e| format!("failed reading target {}: {e}", target_file.display()))?;
        if k_hash != t_hash {
            return Err(format!(
                "content mismatch right before mutation ({} vs {})",
                keeper_file.display(),
                target_file.display()
            ));
        }
    }
    Ok(t_meta.len())
}

fn verify_folder_pair_matches(
    keeper_dir: &Path,
    target_dir: &Path,
    require_exact_cardinality: bool,
) -> Result<Vec<(PathBuf, u64)>, String> {
    let k_meta = fs::symlink_metadata(keeper_dir).map_err(|e| {
        format!(
            "keeper folder unavailable before mutation ({}): {e}",
            keeper_dir.display()
        )
    })?;
    if k_meta.file_type().is_symlink() || !k_meta.is_dir() {
        return Err(format!(
            "keeper is not a directory: {}",
            keeper_dir.display()
        ));
    }
    let t_meta = fs::symlink_metadata(target_dir).map_err(|e| {
        format!(
            "target folder unavailable before mutation ({}): {e}",
            target_dir.display()
        )
    })?;
    if t_meta.file_type().is_symlink() || !t_meta.is_dir() {
        return Err(format!(
            "target is not a directory: {}",
            target_dir.display()
        ));
    }

    let keeper_files = collect_dir_user_files(keeper_dir)?;
    let target_files = collect_dir_user_files(target_dir)?;
    if require_exact_cardinality && keeper_files.len() != target_files.len() {
        return Err("folder file count changed before mutation".to_string());
    }

    let mut pairs = Vec::with_capacity(target_files.len());
    for rel in target_files.keys() {
        if !keeper_files.contains_key(rel) {
            return Err(format!(
                "target file {} missing from keeper folder {}",
                rel.display(),
                keeper_dir.display()
            ));
        }
        let len = verify_file_pair_matches(&keeper_dir.join(rel), &target_dir.join(rel))?;
        pairs.push((rel.clone(), len));
    }
    Ok(pairs)
}

fn verify_virtual_keeper_and_target(
    keeper_container: &Path,
    entry_name: &str,
    target_file: &Path,
) -> Result<(), String> {
    if has_symlink_ancestor(keeper_container) {
        return Err(format!(
            "refusing keeper archive container with symlinked ancestor directory: {}",
            keeper_container.display()
        ));
    }
    if has_symlink_ancestor(target_file) {
        return Err(format!(
            "refusing target path with symlinked ancestor directory: {}",
            target_file.display()
        ));
    }
    if !crate::archive::is_archive_extension(keeper_container) {
        return Err(format!(
            "virtual keeper container does not have a supported archive extension: {}",
            keeper_container.display()
        ));
    }
    crate::archive::verify_archive_entry_matches_target(keeper_container, entry_name, target_file)
}

fn execute_single_item(
    req: &RemediationRequest,
    platform: &dyn PlatformOps,
    clean_keeper: &Path,
    virtual_entry: Option<&(String, u64)>,
    clean_target: &Path,
    is_dir: bool,
) -> Result<Option<String>, String> {
    let keeper_is_virtual = virtual_entry.is_some();
    if has_symlink_ancestor(clean_keeper) {
        return Err(format!(
            "refusing keeper path with symlinked ancestor directory: {}",
            clean_keeper.display()
        ));
    }
    if has_symlink_ancestor(clean_target) {
        return Err(format!(
            "refusing target path with symlinked ancestor directory: {}",
            clean_target.display()
        ));
    }
    if req.action == RemediationAction::Delete {
        check_protected_root_target(clean_target, &req.scan_root, "delete")?;
    }
    if !is_dir {
        let len = if let Some((entry_name, _)) = virtual_entry {
            match req.action {
                RemediationAction::Hardlink => {
                    return Err("cannot hardlink against virtual archive entry keeper".to_string());
                }
                RemediationAction::Reflink => {
                    return Err("cannot reflink against virtual archive entry keeper".to_string());
                }
                RemediationAction::Delete | RemediationAction::Recycle => {
                    verify_virtual_keeper_and_target(clean_keeper, entry_name, clean_target)?;
                    0
                }
            }
        } else {
            let l = verify_file_pair_matches(clean_keeper, clean_target)?;
            if matches!(
                req.action,
                RemediationAction::Delete | RemediationAction::Recycle
            ) {
                let k_meta = fs::symlink_metadata(clean_keeper)
                    .map_err(|e| format!("failed to stat {}: {e}", clean_keeper.display()))?;
                let t_meta = fs::symlink_metadata(clean_target)
                    .map_err(|e| format!("failed to stat {}: {e}", clean_target.display()))?;
                let same_ino = meta_dev(&k_meta) == meta_dev(&t_meta)
                    && meta_ino(&k_meta) == meta_ino(&t_meta)
                    && meta_ino(&k_meta) != 0;
                if same_ino && (meta_nlink(&t_meta) <= 1 || meta_nlink(&k_meta) <= 1) {
                    return Err(format!(
                        "refusing to {}: target {} shares sole inode (nlink <= 1) with keeper {}",
                        req.action.as_str(),
                        clean_target.display(),
                        clean_keeper.display()
                    ));
                }
            }
            l
        };
        match req.action {
            RemediationAction::Recycle => {
                let dest = move_to_recycle(
                    clean_keeper,
                    clean_target,
                    &req.scan_root,
                    req.create_recycle_if_missing,
                    false,
                )?;
                Ok(Some(dest.to_string_lossy().into_owned()))
            }
            RemediationAction::Delete => {
                fs::remove_file(clean_target)
                    .map_err(|e| format!("failed to remove {}: {e}", clean_target.display()))?;
                Ok(None)
            }
            RemediationAction::Hardlink => {
                if keeper_is_virtual {
                    return Err("cannot hardlink against virtual archive entry keeper".to_string());
                }
                atomic_replace_hardlink(clean_keeper, clean_target)?;
                Ok(None)
            }
            RemediationAction::Reflink => {
                if keeper_is_virtual {
                    return Err("cannot reflink against virtual archive entry keeper".to_string());
                }
                if len > 0 {
                    platform
                        .dedupe_extents(clean_keeper, clean_target, len)
                        .map_err(|e| {
                            format!(
                                "reflink failed ({} -> {}): {e}",
                                clean_keeper.display(),
                                clean_target.display()
                            )
                        })?;
                }
                Ok(None)
            }
        }
    } else {
        let require_exact = matches!(
            req.action,
            RemediationAction::Reflink | RemediationAction::Hardlink
        );
        let pairs = verify_folder_pair_matches(clean_keeper, clean_target, require_exact)?;
        match req.action {
            RemediationAction::Recycle => {
                let dest = move_to_recycle(
                    clean_keeper,
                    clean_target,
                    &req.scan_root,
                    req.create_recycle_if_missing,
                    true,
                )?;
                Ok(Some(dest.to_string_lossy().into_owned()))
            }
            RemediationAction::Delete => {
                fs::remove_dir_all(clean_target).map_err(|e| {
                    format!("failed to remove folder {}: {e}", clean_target.display())
                })?;
                Ok(None)
            }
            RemediationAction::Hardlink => {
                for (rel, _) in pairs {
                    let k_file = clean_keeper.join(&rel);
                    let t_file = clean_target.join(&rel);
                    let k_meta = fs::symlink_metadata(&k_file)
                        .map_err(|e| format!("failed to stat {}: {e}", k_file.display()))?;
                    let t_meta = fs::symlink_metadata(&t_file)
                        .map_err(|e| format!("failed to stat {}: {e}", t_file.display()))?;
                    if meta_dev(&k_meta) == meta_dev(&t_meta)
                        && meta_ino(&k_meta) == meta_ino(&t_meta)
                        && meta_ino(&k_meta) != 0
                    {
                        continue;
                    }
                    atomic_replace_hardlink(&k_file, &t_file)?;
                }
                Ok(None)
            }
            RemediationAction::Reflink => {
                for (rel, len) in pairs {
                    if len == 0 {
                        continue;
                    }
                    let k_file = clean_keeper.join(&rel);
                    let t_file = clean_target.join(&rel);
                    platform
                        .dedupe_extents(&k_file, &t_file, len)
                        .map_err(|e| {
                            format!(
                                "folder reflink failed ({} -> {}): {e}",
                                k_file.display(),
                                t_file.display()
                            )
                        })?;
                }
                Ok(None)
            }
        }
    }
}

fn atomic_replace_hardlink(keeper_file: &Path, target_file: &Path) -> Result<(), String> {
    let parent = target_file
        .parent()
        .ok_or_else(|| format!("target has no parent directory: {}", target_file.display()))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".syndirstat-hl-{}-{seq}.tmp", std::process::id()));

    fs::hard_link(keeper_file, &tmp_path).map_err(|e| {
        format!(
            "failed to create hardlink {} -> {}: {e}",
            keeper_file.display(),
            tmp_path.display()
        )
    })?;

    if let Err(e) = fs::rename(&tmp_path, target_file) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "failed to replace {} with hardlink: {e}",
            target_file.display()
        ));
    }
    Ok(())
}

fn check_real_dir_if_exists(dir: &Path) -> Result<bool, String> {
    if has_symlink_ancestor(dir) {
        return Err(format!(
            "refusing #recycle path with symlinked ancestor: {}",
            dir.display()
        ));
    }
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "refusing unsafe #recycle path (symlink or non-directory): {}",
                    dir.display()
                ));
            }
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("failed to stat #recycle {}: {e}", dir.display())),
    }
}

fn ensure_recycle_root(
    recycle_root: &Path,
    allow_create_dsm: bool,
    is_dsm_share: bool,
) -> Result<(), String> {
    if check_real_dir_if_exists(recycle_root)? {
        return Ok(());
    }
    if is_dsm_share && !allow_create_dsm {
        return Err(format!(
            "DSM Recycle Bin not enabled at {} (enable Recycle Bin in DSM Control Panel or set create_recycle_if_missing = true)",
            recycle_root.display()
        ));
    }
    if let Some(parent) = recycle_root.parent() {
        if has_symlink_ancestor(parent) {
            return Err(format!(
                "refusing recycle parent with symlinked ancestor: {}",
                parent.display()
            ));
        }
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create recycle parent {}: {e}", parent.display()))?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(recycle_root) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            if check_real_dir_if_exists(recycle_root)? {
                Ok(())
            } else {
                Err(format!(
                    "failed to verify #recycle directory {}",
                    recycle_root.display()
                ))
            }
        }
        Err(e) => Err(format!(
            "failed to create #recycle directory {}: {e}",
            recycle_root.display()
        )),
    }
}

fn create_subdir_no_symlink(base_dir: &Path, rel_sub: &Path) -> Result<(), String> {
    let mut cur = base_dir.to_path_buf();
    for comp in rel_sub.components() {
        let Component::Normal(seg) = comp else {
            return Err(format!(
                "invalid relative recycle path component in {}",
                rel_sub.display()
            ));
        };
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(format!(
                        "refusing symlink or non-directory under #recycle: {}",
                        cur.display()
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(&cur) {
                Ok(()) => {}
                Err(ce) if ce.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&cur).map_err(|se| {
                        format!("failed to stat recycle dir {}: {se}", cur.display())
                    })?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(format!(
                            "refusing symlink or non-directory under #recycle: {}",
                            cur.display()
                        ));
                    }
                }
                Err(ce) => {
                    return Err(format!(
                        "failed to create recycle subdirectory {}: {ce}",
                        cur.display()
                    ));
                }
            },
            Err(e) => {
                return Err(format!(
                    "failed to stat recycle subdirectory {}: {e}",
                    cur.display()
                ));
            }
        }
    }
    Ok(())
}

fn move_to_recycle(
    clean_keeper: &Path,
    clean_target: &Path,
    scan_root: &str,
    create_recycle_if_missing: bool,
    is_dir: bool,
) -> Result<PathBuf, String> {
    let loc = resolve_recycle_location(clean_target, clean_keeper, scan_root)?;
    ensure_recycle_root(
        &loc.recycle_root,
        create_recycle_if_missing,
        loc.is_dsm_share,
    )?;

    if let Some(rel_parent) = loc.rel_path.parent()
        && !rel_parent.as_os_str().is_empty()
    {
        create_subdir_no_symlink(&loc.recycle_root, rel_parent)?;
    }

    let empty_reserved = HashSet::new();
    let dest = resolve_collision_free_dest(&loc.recycle_root, &loc.rel_path, &empty_reserved);
    if has_symlink_ancestor(&dest) {
        return Err(format!(
            "refusing recycle destination with symlinked ancestor: {}",
            dest.display()
        ));
    }

    match fs::rename(clean_target, &dest) {
        Ok(()) => Ok(dest),
        Err(e) if is_exdev_error(&e) => {
            if is_dir {
                copy_verify_remove_dir(clean_target, &dest)?;
            } else {
                copy_verify_remove_file(clean_target, &dest)?;
            }
            Ok(dest)
        }
        Err(e) => Err(format!(
            "failed to move {} to {}: {e}",
            clean_target.display(),
            dest.display()
        )),
    }
}

fn is_exdev_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(libc::EXDEV)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

fn copy_verify_remove_file(src: &Path, dest: &Path) -> Result<(), String> {
    let dest_parent = dest
        .parent()
        .ok_or_else(|| format!("invalid dest parent for {}", dest.display()))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_dest = dest_parent.join(format!(".syndirstat-mv-{}-{seq}.tmp", std::process::id()));

    let src_hash = blake3_file(src).map_err(|e| {
        format!(
            "failed to read source {} during EXDEV fallback: {e}",
            src.display()
        )
    })?;

    let copy_res = (|| -> io::Result<()> {
        let (mut reader, _meta) = crate::platform::open_regular_nofollow(src, false)?;
        let mut writer = File::create(&tmp_dest)?;
        let mut buf = vec![0u8; HASH_BUF_SIZE];
        let mut hasher = blake3::Hasher::new();
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
        }
        writer.sync_all()?;
        if hasher.finalize() != src_hash {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "checksum mismatch after cross-device copy",
            ));
        }
        fs::rename(&tmp_dest, dest)?;
        sync_dir_best_effort(dest_parent);
        Ok(())
    })();

    if let Err(e) = copy_res {
        let _ = fs::remove_file(&tmp_dest);
        return Err(format!(
            "cross-device recycle copy failed ({} -> {}): {e}",
            src.display(),
            dest.display()
        ));
    }

    fs::remove_file(src).map_err(|e| {
        format!(
            "copied {} to {} but failed to remove original: {e}",
            src.display(),
            dest.display()
        )
    })?;
    Ok(())
}

fn dir_snapshot_signature(
    files: &BTreeMap<PathBuf, fs::Metadata>,
) -> Vec<(PathBuf, u64, i64, u32)> {
    files
        .iter()
        .map(|(rel, meta)| {
            let (msec, mnsec) = crate::dedupe::meta_mtime(meta);
            (rel.clone(), meta.len(), msec, mnsec)
        })
        .collect()
}

fn sync_dir_best_effort(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn copy_verify_remove_dir(src: &Path, dest: &Path) -> Result<(), String> {
    copy_verify_remove_dir_with_hook(src, dest, || Ok(()))
}

fn copy_verify_remove_dir_with_hook<F>(
    src: &Path,
    dest: &Path,
    post_copy_hook: F,
) -> Result<(), String>
where
    F: FnOnce() -> Result<(), String>,
{
    let dest_parent = dest
        .parent()
        .ok_or_else(|| format!("invalid dest parent for {}", dest.display()))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_dest = dest_parent.join(format!(
        ".syndirstat-mvdir-{}-{seq}.tmp",
        std::process::id()
    ));

    let copy_res = (|| -> Result<(), String> {
        fs::create_dir_all(&tmp_dest)
            .map_err(|e| format!("failed creating temp dir {}: {e}", tmp_dest.display()))?;
        let initial_files = collect_dir_user_files(src)?;
        let initial_sig = dir_snapshot_signature(&initial_files);
        let mut buf = vec![0u8; HASH_BUF_SIZE];

        for (rel, init_meta) in &initial_files {
            let s_file = src.join(rel);
            let d_file = tmp_dest.join(rel);
            if let Some(p) = d_file.parent() {
                fs::create_dir_all(p)
                    .map_err(|e| format!("failed creating dir {}: {e}", p.display()))?;
            }
            let (mut reader, src_meta) = crate::platform::open_regular_nofollow(&s_file, false)
                .map_err(|e| format!("failed opening {}: {e}", s_file.display()))?;
            let (init_sec, init_nsec) = crate::dedupe::meta_mtime(init_meta);
            let (cur_sec, cur_nsec) = crate::dedupe::meta_mtime(&src_meta);
            if src_meta.len() != init_meta.len() || cur_sec != init_sec || cur_nsec != init_nsec {
                return Err(format!(
                    "source file {} changed during cross-device copy; move aborted",
                    s_file.display()
                ));
            }

            let mut writer = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&d_file)
                .map_err(|e| format!("failed creating {}: {e}", d_file.display()))?;
            let mut hasher = blake3::Hasher::new();
            let mut copied = 0u64;
            loop {
                let n = reader
                    .read(&mut buf)
                    .map_err(|e| format!("failed reading {}: {e}", s_file.display()))?;
                if n == 0 {
                    break;
                }
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| format!("failed writing {}: {e}", d_file.display()))?;
                hasher.update(&buf[..n]);
                copied = copied.saturating_add(n as u64);
            }
            if copied != src_meta.len() {
                return Err(format!(
                    "copied length mismatch for {} ({} != {})",
                    s_file.display(),
                    copied,
                    src_meta.len()
                ));
            }
            writer
                .sync_all()
                .map_err(|e| format!("failed syncing {}: {e}", d_file.display()))?;
            let dst_meta = writer
                .metadata()
                .map_err(|e| format!("failed stating {}: {e}", d_file.display()))?;
            if dst_meta.len() != src_meta.len() {
                return Err(format!(
                    "destination length mismatch for {} ({} != {})",
                    d_file.display(),
                    dst_meta.len(),
                    src_meta.len()
                ));
            }
            drop(writer);
            if let Some(p) = d_file.parent() {
                sync_dir_best_effort(p);
            }

            let src_hash = hasher.finalize();
            let dst_hash = blake3_file(&d_file)
                .map_err(|e| format!("failed verifying {}: {e}", d_file.display()))?;
            if src_hash != dst_hash {
                return Err(format!("checksum mismatch copying {}", s_file.display()));
            }
        }

        post_copy_hook()?;

        let final_files = collect_dir_user_files(src)?;
        if dir_snapshot_signature(&final_files) != initial_sig {
            return Err(format!(
                "source directory {} changed during cross-device copy; move aborted",
                src.display()
            ));
        }

        fs::rename(&tmp_dest, dest).map_err(|e| {
            format!(
                "failed renaming {} -> {}: {e}",
                tmp_dest.display(),
                dest.display()
            )
        })?;
        sync_dir_best_effort(dest_parent);
        Ok(())
    })();

    if let Err(e) = copy_res {
        let _ = fs::remove_dir_all(&tmp_dest);
        return Err(e);
    }

    fs::remove_dir_all(src).map_err(|e| {
        format!(
            "copied {} to {} but failed to remove original: {e}",
            src.display(),
            dest.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;
    use crate::models::{DedupeGroupKind, DuplicateGroup, DuplicateItem};
    use crate::platform::{ExtentSummary, MockPlatform};

    fn make_item(path: &str, size: u64, mtime: i64, in_recycle: bool) -> DuplicateItem {
        let name = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        DuplicateItem {
            path: path.to_string(),
            name,
            size,
            allocated: size,
            mtime,
            dev: 1,
            ino: 1,
            shared_extents: false,
            in_recycle,
            is_keeper: false,
            locked_keeper: false,
            ..Default::default()
        }
    }

    fn make_group(id: &str, kind: DedupeGroupKind, items: Vec<DuplicateItem>) -> DuplicateGroup {
        let size = items.first().map(|i| i.size).unwrap_or(0);
        DuplicateGroup {
            id: id.to_string(),
            kind,
            hash: "deadbeef".to_string(),
            size,
            reclaimable_bytes: size.saturating_mul(items.len().saturating_sub(1) as u64),
            physical_reclaimable_bytes: size.saturating_mul(items.len().saturating_sub(1) as u64),
            already_reflinked: false,
            items,
            ..Default::default()
        }
    }

    #[test]
    fn priority_tuple_prefers_preferred_root_clean_name_and_live_over_recycle() {
        let mut report = DuplicateReport {
            groups: vec![make_group(
                "g1",
                DedupeGroupKind::File,
                vec![
                    make_item("/volume1/photo/#recycle/IMG_1.jpg", 1024, 10, true),
                    make_item("/volume1/Downloads/IMG_1 (1).jpg", 1024, 100, false),
                    make_item("/volume1/photo/IMG_1.jpg", 1024, 200, false),
                ],
            )],
            ..Default::default()
        };

        let policy = KeepPolicy {
            preferred_roots: vec!["/volume1/photo".to_string()],
            protected_roots: Vec::new(),
            time_pref: TimePref::Oldest,
            prefer_clean_paths: true,
        };
        apply_keep_policy(&mut report, &policy);

        let items = &report.groups[0].items;
        assert_eq!(items[0].path, "/volume1/photo/IMG_1.jpg");
        assert!(items[0].is_keeper);
        assert_eq!(items[1].path, "/volume1/Downloads/IMG_1 (1).jpg");
        assert!(!items[1].is_keeper);
        assert_eq!(items[2].path, "/volume1/photo/#recycle/IMG_1.jpg");
        assert!(!items[2].is_keeper);
    }

    #[test]
    fn prefix_matching_is_component_aware() {
        let mut report = DuplicateReport {
            groups: vec![make_group(
                "g1",
                DedupeGroupKind::File,
                vec![
                    make_item("/volume1/photos2/a.jpg", 1024, 10, false),
                    make_item("/volume1/photo/a.jpg", 1024, 200, false),
                ],
            )],
            ..Default::default()
        };

        let policy = KeepPolicy {
            preferred_roots: vec!["/volume1/photo".to_string()],
            protected_roots: vec!["/volume1/photo".to_string()],
            time_pref: TimePref::Oldest,
            prefer_clean_paths: true,
        };
        apply_keep_policy(&mut report, &policy);

        let items = &report.groups[0].items;
        assert_eq!(items[0].path, "/volume1/photo/a.jpg");
        assert!(items[0].is_keeper);
        assert!(items[0].locked_keeper);
        assert_eq!(items[1].path, "/volume1/photos2/a.jpg");
        assert!(!items[1].is_keeper);
        assert!(!items[1].locked_keeper);
    }

    #[test]
    fn protected_roots_locks_all_and_all_recycle_retains_one_keeper() {
        let mut report = DuplicateReport {
            groups: vec![
                make_group(
                    "all_protected",
                    DedupeGroupKind::File,
                    vec![
                        make_item("/volume1/Masters/b.raw", 2048, 200, false),
                        make_item("/volume1/Masters/a.raw", 2048, 100, false),
                    ],
                ),
                make_group(
                    "all_recycle",
                    DedupeGroupKind::File,
                    vec![
                        make_item("/volume1/share/#recycle/sub/b.jpg", 2048, 200, true),
                        make_item("/volume1/share/#recycle/a.jpg", 2048, 100, true),
                    ],
                ),
            ],
            ..Default::default()
        };

        let policy = KeepPolicy {
            preferred_roots: Vec::new(),
            protected_roots: vec!["/volume1/Masters".to_string()],
            time_pref: TimePref::Oldest,
            prefer_clean_paths: true,
        };
        apply_keep_policy(&mut report, &policy);

        let protected_items = &report.groups[0].items;
        assert!(protected_items.iter().all(|i| i.locked_keeper));
        assert_eq!(protected_items.iter().filter(|i| i.is_keeper).count(), 1);
        let removable_targets = protected_items
            .iter()
            .filter(|i| !i.is_keeper && !i.locked_keeper)
            .count();
        assert_eq!(removable_targets, 0);

        let recycle_items = &report.groups[1].items;
        assert_eq!(recycle_items.iter().filter(|i| i.is_keeper).count(), 1);
        assert_eq!(recycle_items[0].path, "/volume1/share/#recycle/a.jpg");
    }

    #[test]
    fn keep_policy_respects_time_pref_newest_and_clean_path_toggle() {
        let mut report = DuplicateReport {
            groups: vec![make_group(
                "g-time",
                DedupeGroupKind::File,
                vec![
                    make_item("/data/a/doc copy.pdf", 1024, 100, false),
                    make_item("/data/z/doc.pdf", 1024, 100, false),
                    make_item("/data/m/doc_newest.pdf", 1024, 300, false),
                ],
            )],
            ..Default::default()
        };

        apply_keep_policy(
            &mut report,
            &KeepPolicy {
                time_pref: TimePref::Newest,
                prefer_clean_paths: true,
                ..Default::default()
            },
        );
        assert_eq!(report.groups[0].items[0].path, "/data/m/doc_newest.pdf");

        apply_keep_policy(
            &mut report,
            &KeepPolicy {
                time_pref: TimePref::Oldest,
                prefer_clean_paths: true,
                ..Default::default()
            },
        );
        // Same mtime=100: clean "doc.pdf" beats noisy "doc copy.pdf".
        assert_eq!(report.groups[0].items[0].path, "/data/z/doc.pdf");

        apply_keep_policy(
            &mut report,
            &KeepPolicy {
                time_pref: TimePref::Oldest,
                prefer_clean_paths: false,
                ..Default::default()
            },
        );
        // With prefer_clean_paths = false, falls straight to lexicographic path.
        assert_eq!(report.groups[0].items[0].path, "/data/a/doc copy.pdf");
    }

    #[test]
    fn enforces_keeper_dsm_and_confirm_permanent_invariants() {
        let tmp = TempDir::new().unwrap();
        let keeper = tmp.path().join("keeper.bin");
        let target = tmp.path().join("target.bin");
        fs::write(&keeper, b"same-content").unwrap();
        fs::write(&target, b"same-content").unwrap();
        let platform = MockPlatform::default();

        // dry_run defaults to true in JSON when omitted.
        let parsed: RemediationRequest = serde_json::from_str(r#"{"operations": []}"#).unwrap();
        assert!(parsed.dry_run);

        // target_paths includes keeper_path -> Err
        let self_target_req = RemediationRequest {
            action: RemediationAction::Recycle,
            dry_run: true,
            confirm_permanent: false,
            create_recycle_if_missing: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g1".to_string(),
                keeper_path: keeper.to_string_lossy().into_owned(),
                target_paths: vec![format!("{}/./keeper.bin", tmp.path().display())],
            }],
        };
        assert!(plan_remediation(&self_target_req, &platform).is_err());
        assert!(execute_remediation(&self_target_req, &platform, None).is_err());

        // Missing keeper -> Err
        let missing_keeper_req = RemediationRequest {
            action: RemediationAction::Recycle,
            dry_run: true,
            confirm_permanent: false,
            create_recycle_if_missing: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g1".to_string(),
                keeper_path: tmp
                    .path()
                    .join("missing.bin")
                    .to_string_lossy()
                    .into_owned(),
                target_paths: vec![target.to_string_lossy().into_owned()],
            }],
        };
        assert!(plan_remediation(&missing_keeper_req, &platform).is_err());
        assert!(execute_remediation(&missing_keeper_req, &platform, None).is_err());

        // DSM forbidden paths -> Err
        for forbidden in [
            "/volume1/@docker/overlay/f.bin",
            "/volume1/@synologydrive/db/f.bin",
            "/volume1/@appstore/pkg/f.bin",
            "/volume1/share/#snapshot/GMT/f.bin",
        ] {
            let dsm_req = RemediationRequest {
                action: RemediationAction::Delete,
                dry_run: true,
                confirm_permanent: true,
                create_recycle_if_missing: false,
                scan_root: "/volume1".to_string(),
                operations: vec![RemediationOp {
                    group_id: "g1".to_string(),
                    keeper_path: keeper.to_string_lossy().into_owned(),
                    target_paths: vec![forbidden.to_string()],
                }],
            };
            assert!(plan_remediation(&dsm_req, &platform).is_err());
            assert!(execute_remediation(&dsm_req, &platform, None).is_err());
        }

        // Delete with confirm_permanent = false -> Err on execute, warning on plan
        let unconfirmed_del = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: false,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g1".to_string(),
                keeper_path: keeper.to_string_lossy().into_owned(),
                target_paths: vec![target.to_string_lossy().into_owned()],
            }],
        };
        let plan = plan_remediation(&unconfirmed_del, &platform).unwrap();
        assert!(!plan.warnings.is_empty());
        assert!(execute_remediation(&unconfirmed_del, &platform, None).is_err());
    }

    #[test]
    fn dry_run_records_journal_entries_without_mutating_disk() {
        let tmp = TempDir::new().unwrap();
        let db_dir = tmp.path().join("db");
        let db = Database::new_unchecked_for_test(&db_dir).unwrap();
        let data_dir = tmp.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let keeper = data_dir.join("keeper.bin");
        let target = data_dir.join("dup.bin");
        fs::write(&keeper, vec![42u8; 4096]).unwrap();
        fs::write(&target, vec![42u8; 4096]).unwrap();

        let platform = MockPlatform::default().with_extent(
            &target,
            ExtentSummary {
                first_lba: 100,
                physical_non_shared: 3000,
                shared_bytes: 1096,
                extent_digest: None,
            },
        );

        let req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: true,
            confirm_permanent: true,
            create_recycle_if_missing: false,
            scan_root: data_dir.to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-dry".to_string(),
                keeper_path: keeper.to_string_lossy().into_owned(),
                target_paths: vec![target.to_string_lossy().into_owned()],
            }],
        };

        let outcome = execute_remediation(&req, &platform, Some(&db)).unwrap();
        assert!(outcome.dry_run);
        assert_eq!(outcome.succeeded, 1);
        assert_eq!(outcome.failed, 0);
        assert_eq!(outcome.apparent_bytes, 4096);
        assert_eq!(outcome.physical_freed_bytes, 3000);
        assert!(target.exists(), "dry_run must not delete target");
        assert!(keeper.exists(), "dry_run must not touch keeper");

        let journal = db.list_journal(10).unwrap();
        assert_eq!(journal.len(), 1);
        assert!(journal[0].dry_run);
        assert_eq!(journal[0].status, "dry_run");
        assert_eq!(journal[0].action, "delete");
        assert_eq!(journal[0].logical_bytes, 4096);
        assert_eq!(journal[0].physical_freed_bytes, 3000);
    }

    #[test]
    fn recycle_collision_suffixes_preserve_all_files_within_same_second() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let keeper = root.join("keep/report.pdf");
        let sub = root.join("sub");
        let recycle_sub = root.join("#recycle/sub");
        fs::create_dir_all(keeper.parent().unwrap()).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&recycle_sub).unwrap();

        fs::write(&keeper, b"pdf-payload-v1").unwrap();
        // Existing file already in #recycle/sub/report.pdf
        fs::write(recycle_sub.join("report.pdf"), b"already-recycled").unwrap();

        let target1 = sub.join("report.pdf");
        fs::write(&target1, b"pdf-payload-v1").unwrap();

        let platform = MockPlatform::default();
        let req1 = RemediationRequest {
            action: RemediationAction::Recycle,
            dry_run: false,
            confirm_permanent: false,
            create_recycle_if_missing: true,
            scan_root: root.to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g1".to_string(),
                keeper_path: keeper.to_string_lossy().into_owned(),
                target_paths: vec![target1.to_string_lossy().into_owned()],
            }],
        };
        let out1 = execute_remediation(&req1, &platform, None).unwrap();
        assert_eq!(out1.succeeded, 1);
        let dest1 = PathBuf::from(out1.results[0].dest_path.as_ref().unwrap());
        assert_ne!(dest1, recycle_sub.join("report.pdf"));

        // Recreate same relative file and recycle again in the same second.
        fs::write(&target1, b"pdf-payload-v1").unwrap();
        let out2 = execute_remediation(&req1, &platform, None).unwrap();
        assert_eq!(out2.succeeded, 1);
        let dest2 = PathBuf::from(out2.results[0].dest_path.as_ref().unwrap());
        assert_ne!(dest2, dest1);
        assert_ne!(dest2, recycle_sub.join("report.pdf"));

        assert_eq!(
            fs::read(recycle_sub.join("report.pdf")).unwrap(),
            b"already-recycled"
        );
        assert_eq!(fs::read(&dest1).unwrap(), b"pdf-payload-v1");
        assert_eq!(fs::read(&dest2).unwrap(), b"pdf-payload-v1");
    }

    #[test]
    fn cross_device_exdev_skips_target_without_failing_valid_ops() {
        let tmp = TempDir::new().unwrap();
        let db = Database::new_unchecked_for_test(&tmp.path().join("db")).unwrap();
        let keeper = tmp.path().join("keeper.bin");
        let same_fs = tmp.path().join("same.bin");
        let cross_fs = tmp.path().join("cross.bin");
        fs::write(&keeper, vec![7u8; 8192]).unwrap();
        fs::write(&same_fs, vec![7u8; 8192]).unwrap();
        fs::write(&cross_fs, vec![7u8; 8192]).unwrap();

        let platform = MockPlatform::default();
        let req = RemediationRequest {
            action: RemediationAction::Reflink,
            dry_run: false,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-exdev".to_string(),
                keeper_path: keeper.to_string_lossy().into_owned(),
                target_paths: vec![
                    cross_fs.to_string_lossy().into_owned(),
                    same_fs.to_string_lossy().into_owned(),
                ],
            }],
        };

        let dev_fn = |p: &Path, _meta: &fs::Metadata| -> u64 { if p == cross_fs { 99 } else { 1 } };

        let plan = plan_remediation_with_dev(&req, &platform, &dev_fn).unwrap();
        assert_eq!(plan.eligible_count, 1);
        assert_eq!(plan.items.len(), 2);
        assert!(!plan.items[0].eligible);
        assert_eq!(plan.items[0].physical_freed_bytes, 0);
        assert!(plan.items[0].reason.as_deref().unwrap().contains("EXDEV"));
        assert!(plan.items[1].eligible);
        assert_eq!(plan.items[1].physical_freed_bytes, 8192);

        let outcome = execute_remediation_with_dev(&req, &platform, Some(&db), &dev_fn).unwrap();
        assert_eq!(outcome.succeeded, 1);
        assert_eq!(outcome.failed, 0);
        assert!(outcome.results[0].skipped);
        assert!(!outcome.results[0].succeeded);
        assert_eq!(outcome.results[0].physical_freed_bytes, 0);
        assert!(outcome.results[1].succeeded);
        assert!(!outcome.results[1].skipped);
        assert_eq!(platform.recorded_reflinks().len(), 1);
        assert_eq!(platform.recorded_reflinks()[0].1, same_fs);

        let journal = db.list_journal(10).unwrap();
        assert_eq!(journal.len(), 2);
        assert_eq!(journal[0].status, "succeeded");
        assert_eq!(journal[1].status, "skipped");
    }

    #[test]
    fn folder_reflink_and_hardlink_preserve_trees_and_dedupe_per_file() {
        let tmp = TempDir::new().unwrap();
        let dir_a = tmp.path().join("dirA");
        let dir_b = tmp.path().join("dirB");
        let dir_c = tmp.path().join("dirC");
        for dir in [&dir_a, &dir_b, &dir_c] {
            fs::create_dir_all(dir.join("sub")).unwrap();
            fs::create_dir_all(dir.join("@eaDir")).unwrap();
            fs::write(dir.join("sub/f.bin"), vec![9u8; 4096]).unwrap();
            fs::write(dir.join("@eaDir/thumb.jpg"), b"thumb").unwrap();
        }

        let platform = MockPlatform::default();
        let reflink_req = RemediationRequest {
            action: RemediationAction::Reflink,
            dry_run: false,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "folder-g".to_string(),
                keeper_path: dir_a.to_string_lossy().into_owned(),
                target_paths: vec![dir_b.to_string_lossy().into_owned()],
            }],
        };
        let reflink_out = execute_remediation(&reflink_req, &platform, None).unwrap();
        assert_eq!(reflink_out.succeeded, 1);
        assert_eq!(reflink_out.failed, 0);
        assert!(dir_a.join("sub/f.bin").exists());
        assert!(dir_b.join("sub/f.bin").exists());
        let calls = platform.recorded_reflinks();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, dir_a.join("sub/f.bin"));
        assert_eq!(calls[0].1, dir_b.join("sub/f.bin"));
        assert_eq!(calls[0].2, 4096);

        let hardlink_req = RemediationRequest {
            action: RemediationAction::Hardlink,
            dry_run: false,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "folder-hl".to_string(),
                keeper_path: dir_a.to_string_lossy().into_owned(),
                target_paths: vec![dir_c.to_string_lossy().into_owned()],
            }],
        };
        let hl_out = execute_remediation(&hardlink_req, &platform, None).unwrap();
        assert_eq!(hl_out.succeeded, 1);
        assert!(dir_c.join("sub/f.bin").exists());
        assert!(dir_c.join("@eaDir/thumb.jpg").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let a_ino = fs::metadata(dir_a.join("sub/f.bin")).unwrap().ino();
            let c_ino = fs::metadata(dir_c.join("sub/f.bin")).unwrap().ino();
            assert_eq!(a_ino, c_ino);
        }
    }

    #[test]
    fn fiemap_pinned_bytes_and_already_reflinked_accounting() {
        let tmp = TempDir::new().unwrap();
        let keeper = tmp.path().join("keeper.bin");
        let reflinked = tmp.path().join("reflinked.bin");
        let partial = tmp.path().join("partial.bin");
        fs::write(&keeper, vec![3u8; 4096]).unwrap();
        fs::write(&reflinked, vec![3u8; 4096]).unwrap();
        fs::write(&partial, vec![3u8; 4096]).unwrap();

        let digest = Some([0xAA; 16]);
        let platform = MockPlatform::default()
            .with_extent(
                &keeper,
                ExtentSummary {
                    first_lba: 100,
                    physical_non_shared: 0,
                    shared_bytes: 4096,
                    extent_digest: digest,
                },
            )
            .with_extent(
                &reflinked,
                ExtentSummary {
                    first_lba: 100,
                    physical_non_shared: 0,
                    shared_bytes: 4096,
                    extent_digest: digest,
                },
            )
            .with_extent(
                &partial,
                ExtentSummary {
                    first_lba: 200,
                    physical_non_shared: 2048,
                    shared_bytes: 2048,
                    extent_digest: Some([0xBB; 16]),
                },
            );

        let req = RemediationRequest {
            action: RemediationAction::Reflink,
            dry_run: true,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-ext".to_string(),
                keeper_path: keeper.to_string_lossy().into_owned(),
                target_paths: vec![
                    reflinked.to_string_lossy().into_owned(),
                    partial.to_string_lossy().into_owned(),
                ],
            }],
        };

        let plan = plan_remediation(&req, &platform).unwrap();
        assert_eq!(plan.eligible_count, 1);
        assert!(!plan.items[0].eligible);
        assert_eq!(plan.items[0].physical_freed_bytes, 0);
        assert_eq!(plan.items[0].pinned_bytes, 4096);
        assert!(plan.items[1].eligible);
        assert_eq!(plan.items[1].physical_freed_bytes, 2048);
        assert_eq!(plan.items[1].pinned_bytes, 2048);
    }

    #[test]
    fn resolves_dsm_share_recycle_roots_correctly() {
        let loc = resolve_recycle_location(
            Path::new("/volume1/photo/2024/IMG_1.jpg"),
            Path::new("/volume1/Masters/IMG_1.jpg"),
            "/volume1",
        )
        .unwrap();
        assert!(loc.is_dsm_share);
        assert_eq!(loc.recycle_root, PathBuf::from("/volume1/photo/#recycle"));
        assert_eq!(loc.rel_path, PathBuf::from("2024/IMG_1.jpg"));
    }

    #[test]
    fn intact_item_outranks_missing_or_size_changed_item_and_blocks_corrupt_mutation() {
        let tmp = TempDir::new().unwrap();
        let intact = tmp.path().join("intact.bin");
        let wrong_size = tmp.path().join("wrong_size.bin");
        let missing = tmp.path().join("missing.bin");
        fs::write(&intact, vec![1u8; 2048]).unwrap();
        fs::write(&wrong_size, vec![1u8; 1024]).unwrap();

        let mut report = DuplicateReport {
            groups: vec![make_group(
                "g-intact",
                DedupeGroupKind::File,
                vec![
                    make_item(&missing.to_string_lossy(), 2048, 10, false),
                    make_item(&wrong_size.to_string_lossy(), 2048, 20, false),
                    make_item(&intact.to_string_lossy(), 2048, 300, false),
                ],
            )],
            ..Default::default()
        };
        apply_keep_policy(&mut report, &KeepPolicy::default());
        assert_eq!(report.groups[0].items[0].path, intact.to_string_lossy());
        assert!(report.groups[0].items[0].is_keeper);

        // Same-size content mismatch caught by pre-mutation blake3 check.
        let modified_target = tmp.path().join("modified.bin");
        fs::write(&modified_target, vec![2u8; 2048]).unwrap();
        let req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: false,
            confirm_permanent: true,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-mismatch".to_string(),
                keeper_path: intact.to_string_lossy().into_owned(),
                target_paths: vec![modified_target.to_string_lossy().into_owned()],
            }],
        };
        let db = Database::new_unchecked_for_test(&tmp.path().join("db")).unwrap();
        let out = execute_remediation(&req, &MockPlatform::default(), Some(&db)).unwrap();
        assert_eq!(out.succeeded, 0);
        assert_eq!(out.failed, 1);
        assert!(
            modified_target.exists(),
            "mismatched target must NOT be deleted"
        );
        let journal = db.list_journal(5).unwrap();
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].status, "failed");
    }

    #[test]
    fn journal_write_failure_propagates_error_and_stops_further_mutations() {
        let tmp = TempDir::new().unwrap();
        let db = Database::new_unchecked_for_test(&tmp.path().join("db")).unwrap();
        let conn = rusqlite::Connection::open(db.db_path()).unwrap();
        conn.execute("DROP TABLE remediation_journal", []).unwrap();
        drop(conn);

        let keeper = tmp.path().join("keeper.bin");
        let target1 = tmp.path().join("target1.bin");
        let target2 = tmp.path().join("target2.bin");
        fs::write(&keeper, b"same-bytes").unwrap();
        fs::write(&target1, b"same-bytes").unwrap();
        fs::write(&target2, b"same-bytes").unwrap();

        let platform = MockPlatform::default();
        let dry_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: true,
            confirm_permanent: true,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-jfail-dry".to_string(),
                keeper_path: keeper.to_string_lossy().into_owned(),
                target_paths: vec![target1.to_string_lossy().into_owned()],
            }],
        };
        let dry_err = execute_remediation(&dry_req, &platform, Some(&db)).unwrap_err();
        assert!(dry_err.contains("remediation journal"));

        let live_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: false,
            confirm_permanent: true,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-jfail-live".to_string(),
                keeper_path: keeper.to_string_lossy().into_owned(),
                target_paths: vec![
                    target1.to_string_lossy().into_owned(),
                    target2.to_string_lossy().into_owned(),
                ],
            }],
        };
        let live_err = execute_remediation(&live_req, &platform, Some(&db)).unwrap_err();
        assert!(live_err.contains("remediation journal"));
        assert!(
            target2.exists(),
            "journal write failure must abort batch before mutating target2"
        );
    }

    #[test]
    fn btrfs_subvolume_reflink_allowed_across_distinct_devs_on_same_pool_while_hardlink_rejected() {
        use crate::platform::PoolInfo;

        let tmp = TempDir::new().unwrap();
        let keeper = tmp.path().join("photo/IMG_1.jpg");
        let target = tmp.path().join("backup/IMG_1.jpg");
        fs::create_dir_all(keeper.parent().unwrap()).unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&keeper, vec![7u8; 8192]).unwrap();
        fs::write(&target, vec![7u8; 8192]).unwrap();

        let platform = MockPlatform::default()
            .with_pool(
                10,
                PoolInfo {
                    id: 777,
                    mount_path: "/volume1/photo".to_string(),
                    fs_type: "btrfs".to_string(),
                    is_rotational: false,
                },
            )
            .with_pool(
                20,
                PoolInfo {
                    id: 777,
                    mount_path: "/volume1/backup".to_string(),
                    fs_type: "btrfs".to_string(),
                    is_rotational: false,
                },
            );
        let dev_fn = |p: &Path, _meta: &fs::Metadata| -> u64 {
            if p.starts_with(tmp.path().join("photo")) {
                10
            } else {
                20
            }
        };

        let op = RemediationOp {
            group_id: "g-subvol".to_string(),
            keeper_path: keeper.to_string_lossy().into_owned(),
            target_paths: vec![target.to_string_lossy().into_owned()],
        };

        let hl_req = RemediationRequest {
            action: RemediationAction::Hardlink,
            dry_run: true,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![op.clone()],
        };
        let hl_plan = plan_remediation_with_dev(&hl_req, &platform, &dev_fn).unwrap();
        assert_eq!(hl_plan.eligible_count, 0);
        assert!(!hl_plan.items[0].eligible);
        assert!(
            hl_plan.items[0]
                .reason
                .as_deref()
                .unwrap()
                .contains("EXDEV")
        );

        let rl_req = RemediationRequest {
            action: RemediationAction::Reflink,
            dry_run: false,
            confirm_permanent: false,
            create_recycle_if_missing: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![op],
        };
        let rl_plan = plan_remediation_with_dev(&rl_req, &platform, &dev_fn).unwrap();
        assert_eq!(rl_plan.eligible_count, 1);
        assert!(rl_plan.items[0].eligible);
        assert_eq!(rl_plan.items[0].physical_freed_bytes, 8192);

        let rl_out = execute_remediation_with_dev(&rl_req, &platform, None, &dev_fn).unwrap();
        assert_eq!(rl_out.succeeded, 1);
        assert_eq!(rl_out.failed, 0);
        assert_eq!(platform.recorded_reflinks().len(), 1);
    }

    #[test]
    fn validate_request_rejects_target_inside_keeper_duplicate_targets_and_cross_op_overlaps() {
        let tmp = TempDir::new().unwrap();
        let keeper_dir = tmp.path().join("keeper_dir");
        let nested_target = keeper_dir.join("nested.bin");
        let other_dir = tmp.path().join("other_dir");
        let other_file = other_dir.join("dup.bin");
        let third_file = tmp.path().join("third.bin");
        fs::create_dir_all(&keeper_dir).unwrap();
        fs::create_dir_all(&other_dir).unwrap();
        fs::write(&nested_target, b"abc").unwrap();
        fs::write(&other_file, b"abc").unwrap();
        fs::write(&third_file, b"abc").unwrap();

        let platform = MockPlatform::default();

        // 1. Target nested inside keeper folder.
        let nested_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: true,
            confirm_permanent: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-nested".to_string(),
                keeper_path: keeper_dir.to_string_lossy().into_owned(),
                target_paths: vec![nested_target.to_string_lossy().into_owned()],
            }],
            ..Default::default()
        };
        let err = plan_remediation(&nested_req, &platform).unwrap_err();
        assert!(err.contains("nested inside keeper_path"), "got: {err}");

        // 2. Duplicate target paths across operations.
        let dup_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: true,
            confirm_permanent: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![
                RemediationOp {
                    group_id: "g-1".to_string(),
                    keeper_path: nested_target.to_string_lossy().into_owned(),
                    target_paths: vec![third_file.to_string_lossy().into_owned()],
                },
                RemediationOp {
                    group_id: "g-2".to_string(),
                    keeper_path: other_file.to_string_lossy().into_owned(),
                    target_paths: vec![third_file.to_string_lossy().into_owned()],
                },
            ],
            ..Default::default()
        };
        let err = plan_remediation(&dup_req, &platform).unwrap_err();
        assert!(err.contains("duplicate target path"), "got: {err}");

        // 3. Op A target is an ancestor of Op B keeper.
        let cross_ancestor_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: true,
            confirm_permanent: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![
                RemediationOp {
                    group_id: "g-a".to_string(),
                    keeper_path: third_file.to_string_lossy().into_owned(),
                    target_paths: vec![other_dir.to_string_lossy().into_owned()],
                },
                RemediationOp {
                    group_id: "g-b".to_string(),
                    keeper_path: other_file.to_string_lossy().into_owned(),
                    target_paths: vec![nested_target.to_string_lossy().into_owned()],
                },
            ],
            ..Default::default()
        };
        let err = plan_remediation(&cross_ancestor_req, &platform).unwrap_err();
        assert!(err.contains("ancestor of keeper_path"), "got: {err}");

        // 4. Op A target is nested inside Op B keeper.
        let cross_nested_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: true,
            confirm_permanent: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![
                RemediationOp {
                    group_id: "g-a".to_string(),
                    keeper_path: third_file.to_string_lossy().into_owned(),
                    target_paths: vec![nested_target.to_string_lossy().into_owned()],
                },
                RemediationOp {
                    group_id: "g-b".to_string(),
                    keeper_path: keeper_dir.to_string_lossy().into_owned(),
                    target_paths: vec![other_file.to_string_lossy().into_owned()],
                },
            ],
            ..Default::default()
        };
        let err = plan_remediation(&cross_nested_req, &platform).unwrap_err();
        assert!(err.contains("nested inside keeper_path"), "got: {err}");
    }

    fn build_single_stored_zip(entry_name: &str, data: &[u8]) -> Vec<u8> {
        let crc = crc32fast::hash(data);
        let name_bytes = entry_name.as_bytes();
        let mut out = Vec::new();
        // Local file header (30 bytes)
        out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        let cd_offset = out.len() as u32;
        // Central directory file header (46 bytes)
        out.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0x0800u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(name_bytes);

        let cd_size = (out.len() as u32) - cd_offset;
        // EOCD (22 bytes)
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn rejects_virtual_archive_target_and_allows_remediating_matching_unpacked_file() {
        let tmp = TempDir::new().unwrap();
        let archive_path = tmp.path().join("backup.zip");
        let unpacked_path = tmp.path().join("photo.bin");
        let payload = vec![0x42u8; 4096];
        fs::write(
            &archive_path,
            build_single_stored_zip("inner/photo.bin", &payload),
        )
        .unwrap();
        fs::write(&unpacked_path, &payload).unwrap();
        let platform = MockPlatform::default();

        let virtual_entry = format!("{}::inner/photo.bin", archive_path.display());

        // Reject virtual archive entry as a remediation target.
        let bad_req = RemediationRequest {
            action: RemediationAction::Recycle,
            dry_run: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "arch-1".to_string(),
                keeper_path: unpacked_path.to_string_lossy().into_owned(),
                target_paths: vec![virtual_entry.clone()],
            }],
            ..Default::default()
        };
        let err = plan_remediation(&bad_req, &platform).unwrap_err();
        assert!(
            err.contains("cannot directly remediate virtual archive entry"),
            "unexpected error: {err}"
        );

        // Hardlink/reflink against virtual keeper is skipped safely.
        let reflink_req = RemediationRequest {
            action: RemediationAction::Reflink,
            dry_run: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "arch-1".to_string(),
                keeper_path: virtual_entry.clone(),
                target_paths: vec![unpacked_path.to_string_lossy().into_owned()],
            }],
            ..Default::default()
        };
        let reflink_plan = plan_remediation(&reflink_req, &platform).unwrap();
        assert_eq!(reflink_plan.eligible_count, 0);
        assert!(!reflink_plan.items[0].eligible);

        // Recycling the matching unpacked file while keeping the archive succeeds.
        let recycle_req = RemediationRequest {
            action: RemediationAction::Recycle,
            dry_run: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "arch-1".to_string(),
                keeper_path: virtual_entry.clone(),
                target_paths: vec![unpacked_path.to_string_lossy().into_owned()],
            }],
            ..Default::default()
        };
        let plan = plan_remediation(&recycle_req, &platform).unwrap();
        assert_eq!(plan.eligible_count, 1);
        assert_eq!(plan.apparent_bytes, 4096);

        let outcome = execute_remediation(&recycle_req, &platform, None).unwrap();
        assert_eq!(outcome.succeeded, 1);
        assert_eq!(outcome.failed, 0);
        assert!(!unpacked_path.exists());
        assert!(archive_path.exists());
        assert!(tmp.path().join("#recycle/photo.bin").exists());
    }

    #[test]
    fn media_keep_policy_prefers_intact_resolution_lossless_exif_and_timestamp() {
        let mut corrupt_huge = make_item("/photos/corrupt_4k.jpg", 5000, 100, false);
        corrupt_huge.width = Some(3840);
        corrupt_huge.height = Some(2160);
        corrupt_huge.lossless = true;
        corrupt_huge.exif_fields = 50;
        corrupt_huge.corrupt = true;
        corrupt_huge.defect_reason = Some("truncated JPEG (missing EOI)".to_string());

        let mut lossy_1080 = make_item("/photos/lossy.jpg", 2000, 100, false);
        lossy_1080.width = Some(1920);
        lossy_1080.height = Some(1080);
        lossy_1080.lossless = false;
        lossy_1080.exif_fields = 20;

        let mut lossless_1080_poor_exif = make_item("/photos/lossless_b.png", 3000, 100, false);
        lossless_1080_poor_exif.width = Some(1920);
        lossless_1080_poor_exif.height = Some(1080);
        lossless_1080_poor_exif.lossless = true;
        lossless_1080_poor_exif.exif_fields = 4;

        let mut lossless_1080_rich_exif = make_item("/photos/lossless_a.png", 3200, 200, false);
        lossless_1080_rich_exif.width = Some(1920);
        lossless_1080_rich_exif.height = Some(1080);
        lossless_1080_rich_exif.lossless = true;
        lossless_1080_rich_exif.exif_fields = 12;
        lossless_1080_rich_exif.exif_timestamp = Some(50);

        let mut group = make_group(
            "img-1",
            DedupeGroupKind::Image,
            vec![
                corrupt_huge,
                lossy_1080,
                lossless_1080_poor_exif,
                lossless_1080_rich_exif,
            ],
        );
        group.mode = DedupeMode::Image;
        let mut report = DuplicateReport {
            mode: DedupeMode::Image,
            groups: vec![group],
            ..Default::default()
        };

        apply_keep_policy(&mut report, &KeepPolicy::default());
        let order: Vec<&str> = report.groups[0]
            .items
            .iter()
            .map(|i| i.path.as_str())
            .collect();
        assert_eq!(
            order,
            vec![
                "/photos/lossless_a.png",
                "/photos/lossless_b.png",
                "/photos/lossy.jpg",
                "/photos/corrupt_4k.jpg",
            ]
        );
        assert!(report.groups[0].items[0].is_keeper);
        assert!(!report.groups[0].items[3].is_keeper);
    }

    #[test]
    fn rejects_fake_virtual_keeper_paths_and_crc_mismatches() {
        let tmp = TempDir::new().unwrap();
        let fake_txt = tmp.path().join("notes.txt");
        let real_zip = tmp.path().join("backup.zip");
        let target = tmp.path().join("photo.bin");
        let payload = vec![0x42u8; 4096];
        fs::write(&fake_txt, b"not an archive").unwrap();
        fs::write(
            &real_zip,
            build_single_stored_zip("inner/photo.bin", &payload),
        )
        .unwrap();
        fs::write(&target, &payload).unwrap();
        let platform = MockPlatform::default();

        // 1. Non-archive container before `::` must be rejected.
        let non_archive_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: false,
            confirm_permanent: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-non-arch".to_string(),
                keeper_path: format!("{}::inner/photo.bin", fake_txt.display()),
                target_paths: vec![target.to_string_lossy().into_owned()],
            }],
            ..Default::default()
        };
        assert!(plan_remediation(&non_archive_req, &platform).is_err());
        assert!(execute_remediation(&non_archive_req, &platform, None).is_err());
        assert!(target.exists());

        // 2. Real archive container with nonexistent `::` entry must be rejected.
        let fake_entry_req = RemediationRequest {
            action: RemediationAction::Recycle,
            dry_run: false,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-fake-entry".to_string(),
                keeper_path: format!("{}::nonexistent", real_zip.display()),
                target_paths: vec![target.to_string_lossy().into_owned()],
            }],
            ..Default::default()
        };
        assert!(plan_remediation(&fake_entry_req, &platform).is_err());
        assert!(execute_remediation(&fake_entry_req, &platform, None).is_err());
        assert!(target.exists());

        // 3. Real archive entry with same length but mismatched CRC32 must fail before Delete.
        fs::write(&target, vec![0x99u8; 4096]).unwrap();
        let crc_mismatch_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: false,
            confirm_permanent: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-crc".to_string(),
                keeper_path: format!("{}::inner/photo.bin", real_zip.display()),
                target_paths: vec![target.to_string_lossy().into_owned()],
            }],
            ..Default::default()
        };
        let outcome = execute_remediation(&crc_mismatch_req, &platform, None).unwrap();
        assert_eq!(outcome.succeeded, 0);
        assert_eq!(outcome.failed, 1);
        assert!(
            outcome.results[0]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("CRC32 mismatch")),
            "unexpected outcome: {:?}",
            outcome.results[0].error
        );
        assert!(target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_ancestor_sole_keeper_recycle_symlink_and_delete_roots() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let real_dir = tmp.path().join("real_dir");
        fs::create_dir_all(&real_dir).unwrap();
        let sole_keeper = real_dir.join("sole.bin");
        fs::write(&sole_keeper, b"precious sole copy").unwrap();

        let sym_dir = tmp.path().join("sym_dir");
        symlink(&real_dir, &sym_dir).unwrap();
        let aliased_target = sym_dir.join("sole.bin");

        let platform = MockPlatform::default();
        let sym_req = RemediationRequest {
            action: RemediationAction::Delete,
            dry_run: false,
            confirm_permanent: true,
            scan_root: tmp.path().to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-sym".to_string(),
                keeper_path: sole_keeper.to_string_lossy().into_owned(),
                target_paths: vec![aliased_target.to_string_lossy().into_owned()],
            }],
            ..Default::default()
        };
        assert!(plan_remediation(&sym_req, &platform).is_err());
        assert!(execute_remediation(&sym_req, &platform, None).is_err());
        assert!(sole_keeper.exists());

        // Symlinked #recycle directory must be rejected.
        let outside_dir = tmp.path().join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let scan_dir = tmp.path().join("scan");
        fs::create_dir_all(&scan_dir).unwrap();
        let k2 = scan_dir.join("k.bin");
        let t2 = scan_dir.join("t.bin");
        fs::write(&k2, b"same").unwrap();
        fs::write(&t2, b"same").unwrap();
        symlink(&outside_dir, scan_dir.join("#recycle")).unwrap();

        let recycle_sym_req = RemediationRequest {
            action: RemediationAction::Recycle,
            dry_run: false,
            scan_root: scan_dir.to_string_lossy().into_owned(),
            operations: vec![RemediationOp {
                group_id: "g-rec-sym".to_string(),
                keeper_path: k2.to_string_lossy().into_owned(),
                target_paths: vec![t2.to_string_lossy().into_owned()],
            }],
            ..Default::default()
        };
        let out = execute_remediation(&recycle_sym_req, &platform, None).unwrap();
        assert_eq!(out.succeeded, 0);
        assert_eq!(out.failed, 1);
        assert!(t2.exists());

        // Delete on /, /volume*, DSM share roots, and scan_root itself must be rejected.
        for protected_root in [
            "/".to_string(),
            "/volume1".to_string(),
            "/volume1/share".to_string(),
            scan_dir.to_string_lossy().into_owned(),
        ] {
            let root_del = RemediationRequest {
                action: RemediationAction::Delete,
                dry_run: true,
                confirm_permanent: true,
                scan_root: scan_dir.to_string_lossy().into_owned(),
                operations: vec![RemediationOp {
                    group_id: "g-root".to_string(),
                    keeper_path: k2.to_string_lossy().into_owned(),
                    target_paths: vec![protected_root],
                }],
                ..Default::default()
            };
            assert!(plan_remediation(&root_del, &platform).is_err());
        }

        // Case-insensitive DSM forbidden check.
        assert!(is_dsm_forbidden_path("/volume1/@ActiveBackup/x"));
        assert!(is_dsm_forbidden_path("/volume1/@activebackup/x"));
        assert!(is_dsm_forbidden_path("/volume1/@DOCKER/x"));
        assert!(is_dsm_forbidden_path("/volume1/share/#SNAPSHOT/x"));
    }

    #[test]
    fn apply_keep_policy_reranking_normalizes_similarity_size_and_reclaimable_bytes() {
        let mut old_keeper = make_item("/photos/other/big.jpg", 5000, 100, false);
        old_keeper.width = Some(1920);
        old_keeper.height = Some(1080);
        old_keeper.is_keeper = true;
        old_keeper.similarity_pct = Some(100.0);

        let mut preferred_new = make_item("/photos/preferred/med.jpg", 2000, 200, false);
        preferred_new.width = Some(1920);
        preferred_new.height = Some(1080);
        preferred_new.is_keeper = false;
        preferred_new.similarity_pct = Some(91.5);

        let mut third = make_item("/photos/other/small.jpg", 1500, 300, false);
        third.width = Some(1280);
        third.height = Some(720);
        third.is_keeper = false;
        third.similarity_pct = Some(88.0);

        let mut group = make_group(
            "img-rerank",
            DedupeGroupKind::Image,
            vec![old_keeper, preferred_new, third],
        );
        group.mode = DedupeMode::Image;
        group.similarity_pct = Some(91.5);

        let mut report = DuplicateReport {
            mode: DedupeMode::Image,
            groups: vec![group],
            ..Default::default()
        };

        let policy = KeepPolicy {
            preferred_roots: vec!["/photos/preferred".to_string()],
            ..Default::default()
        };
        apply_keep_policy(&mut report, &policy);

        let g = &report.groups[0];
        assert_eq!(g.items[0].path, "/photos/preferred/med.jpg");
        assert!(g.items[0].is_keeper);
        assert_eq!(g.items[0].similarity_pct, Some(100.0));

        assert_eq!(g.items[1].path, "/photos/other/big.jpg");
        assert!(!g.items[1].is_keeper);
        assert_eq!(g.items[1].similarity_pct, Some(91.5));

        assert_eq!(g.items[2].path, "/photos/other/small.jpg");
        assert!(!g.items[2].is_keeper);
        assert_eq!(g.items[2].similarity_pct, Some(88.0));

        assert_eq!(g.size, 2000);
        assert_eq!(g.reclaimable_bytes, 5000 + 1500);
        assert_eq!(report.reclaimable_bytes, 6500);
    }

    #[test]
    fn copy_verify_remove_dir_aborts_if_new_file_appears_mid_copy() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src_folder");
        let dest = dir.path().join("recycle_dest/src_folder");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(src.join("a.bin"), b"initial-content").unwrap();

        let injected_file = src.join("late_arrival.bin");
        let err = copy_verify_remove_dir_with_hook(&src, &dest, || {
            fs::write(&injected_file, b"new-data").map_err(|e| e.to_string())
        })
        .unwrap_err();

        assert!(
            err.contains("changed") || err.contains("modified") || err.contains("aborted"),
            "unexpected error message: {err}"
        );
        assert!(src.exists(), "source folder must NOT be deleted on abort");
        assert!(src.join("a.bin").exists(), "initial file must remain");
        assert!(injected_file.exists(), "mid-copy file must remain");
        assert!(
            !dest.exists(),
            "incomplete recycle destination must not exist"
        );

        // When no files change mid-copy, copy_verify_remove_dir succeeds and moves the tree.
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/nested.bin"), b"nested-data").unwrap();
        copy_verify_remove_dir(&src, &dest).unwrap();
        assert!(
            !src.exists(),
            "source folder must be removed after clean move"
        );
        assert_eq!(fs::read(dest.join("a.bin")).unwrap(), b"initial-content");
        assert_eq!(
            fs::read(dest.join("late_arrival.bin")).unwrap(),
            b"new-data"
        );
        assert_eq!(
            fs::read(dest.join("sub/nested.bin")).unwrap(),
            b"nested-data"
        );
    }

    #[test]
    fn apply_keep_policy_recomputes_physical_reclaimable_bytes_when_keeper_swaps() {
        let mut item_big = DuplicateItem::new(
            "/vol/archive/photo_big.jpg".to_string(),
            "photo_big.jpg".to_string(),
            20_000_000,
            20_000_000,
            100,
            1,
            10,
            false,
        );
        item_big.width = Some(4000);
        item_big.height = Some(3000);
        item_big.physical_non_shared = Some(20_000_000);
        item_big.is_keeper = true;

        let mut item_small = DuplicateItem::new(
            "/vol/preferred/photo_small.jpg".to_string(),
            "photo_small.jpg".to_string(),
            5_000_000,
            5_000_000,
            200,
            1,
            11,
            false,
        );
        item_small.width = Some(1920);
        item_small.height = Some(1080);
        item_small.physical_non_shared = Some(2_000_000); // partially shared on Btrfs
        item_small.is_keeper = false;

        let mut report = DuplicateReport {
            mode: DedupeMode::Image,
            reclaimable_bytes: 5_000_000,
            physical_reclaimable_bytes: 2_000_000,
            groups: vec![DuplicateGroup {
                id: "image:p_hash:abc".to_string(),
                kind: DedupeGroupKind::Image,
                hash: "abc".to_string(),
                size: 20_000_000,
                reclaimable_bytes: 5_000_000,
                physical_reclaimable_bytes: 2_000_000,
                already_reflinked: false,
                items: vec![item_big, item_small],
                mode: DedupeMode::Image,
                similarity_pct: Some(98.0),
                clip_offset_secs: None,
            }],
            ..Default::default()
        };

        // Prefer /vol/preferred -> swaps keeper to photo_small (5 MB), making photo_big (20 MB) reclaimable!
        let policy = KeepPolicy {
            preferred_roots: vec!["/vol/preferred".to_string()],
            ..Default::default()
        };
        apply_keep_policy(&mut report, &policy);

        assert_eq!(
            report.groups[0].items[0].path,
            "/vol/preferred/photo_small.jpg"
        );
        assert_eq!(report.groups[0].reclaimable_bytes, 20_000_000);
        assert_eq!(report.groups[0].physical_reclaimable_bytes, 20_000_000);
        assert_eq!(report.reclaimable_bytes, 20_000_000);
        assert_eq!(report.physical_reclaimable_bytes, 20_000_000);
    }
}

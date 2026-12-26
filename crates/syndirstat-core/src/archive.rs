use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use crate::db::Database;
use crate::dedupe::{
    ExpectedFileMeta, FileEntry, ReadFailure, collect_matching_files, compare_file_preference,
    flush_db_cache, fstat_matches, full_hash_file, inspect_cached_extent, lookup_cached_digest,
    partial_hash_file, verify_file_lstat,
};
use crate::io_sched::{Cancelled, IoScheduler, READ_BUFFER_BYTES, ScheduledFile};
use crate::models::{
    ArchiveDedupeParams, ArchiveEntryRow, ArchiveMode, CachedHashRow, DedupeGroupKind, DedupeMode,
    DedupeProgress, DuplicateGroup, DuplicateItem, DuplicateReport, HashAlgo, ScanSnapshot,
};
use crate::platform::{ExtentSummary, PlatformOps};
use crate::volumes::lexical_clean;

const DB_BATCH_SIZE: usize = 500;
const ARCHIVE_DB_BATCH_SIZE: usize = 100;
const MAX_7Z_HEADER_COUNT: usize = 1_000_000;

#[derive(Clone)]
struct RamBudget {
    used: Arc<AtomicU64>,
    limit: u64,
}

struct RamReservation {
    used: Arc<AtomicU64>,
    bytes: u64,
}

impl RamBudget {
    fn new(limit: u64) -> Self {
        Self {
            used: Arc::new(AtomicU64::new(0)),
            limit,
        }
    }

    fn empty_reservation(&self) -> RamReservation {
        RamReservation {
            used: Arc::clone(&self.used),
            bytes: 0,
        }
    }

    fn remaining(&self) -> u64 {
        self.limit.saturating_sub(self.used.load(Ordering::Acquire))
    }

    fn try_reserve(&self, bytes: u64) -> Option<RamReservation> {
        let mut res = self.empty_reservation();
        if res.try_grow(bytes, self.limit) {
            Some(res)
        } else {
            None
        }
    }
}

impl RamReservation {
    fn try_grow(&mut self, add: u64, limit: u64) -> bool {
        if add == 0 {
            return true;
        }
        let mut cur = self.used.load(Ordering::Acquire);
        loop {
            let Some(next) = cur.checked_add(add) else {
                return false;
            };
            if next > limit {
                return false;
            }
            match self
                .used
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.bytes = self.bytes.saturating_add(add);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for RamReservation {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.used.fetch_sub(self.bytes, Ordering::AcqRel);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat {
    Zip,
    SevenZ,
    Rar,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
}

impl ArchiveFormat {
    fn is_header_xray_supported(self) -> bool {
        matches!(self, Self::Zip | Self::SevenZ | Self::Rar)
    }

    fn is_tar_family(self) -> bool {
        matches!(
            self,
            Self::Tar | Self::TarGz | Self::TarBz2 | Self::TarXz | Self::TarZst
        )
    }
}

fn detect_archive_format(name: &str) -> Option<ArchiveFormat> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Some(ArchiveFormat::TarGz)
    } else if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz2") {
        Some(ArchiveFormat::TarBz2)
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        Some(ArchiveFormat::TarXz)
    } else if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
        Some(ArchiveFormat::TarZst)
    } else if lower.ends_with(".zip") {
        Some(ArchiveFormat::Zip)
    } else if lower.ends_with(".7z") {
        Some(ArchiveFormat::SevenZ)
    } else if lower.ends_with(".rar") {
        Some(ArchiveFormat::Rar)
    } else if lower.ends_with(".tar") {
        Some(ArchiveFormat::Tar)
    } else {
        None
    }
}

#[derive(Debug, Clone)]
struct ParsedArchiveEntry {
    entry_path: String,
    uncompressed_size: u64,
    crc32: u32,
    block_offset: u64,
    depth: u8,
}

#[derive(Debug, Clone)]
struct IndexedArchiveEntry {
    archive_path: String,
    archive_mtime_sec: i64,
    archive_dev: u64,
    archive_ino: u64,
    archive_in_recycle: bool,
    entry_path: String,
    uncompressed_size: u64,
    crc32: u32,
}

#[derive(Debug, Clone)]
struct UnpackedCrcCandidate {
    file: FileEntry,
    crc32: u32,
}

/// Returns `true` if `path` has a supported archive file extension.
pub fn is_archive_extension(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| detect_archive_format(name).is_some())
}

/// Parses `container` and returns `(uncompressed_size, crc32)` for `entry_name`.
pub fn lookup_archive_entry(container: &Path, entry_name: &str) -> Result<(u64, u32), String> {
    let file_name = container
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("invalid archive container path: {}", container.display()))?;
    let fmt = detect_archive_format(file_name).ok_or_else(|| {
        format!(
            "unsupported archive container extension: {}",
            container.display()
        )
    })?;

    let trimmed = entry_name.trim();
    if trimmed.is_empty() {
        return Err("empty virtual archive entry name".to_string());
    }
    let parts: Vec<String> = trimmed.split("::").map(normalize_entry_path).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err(format!("invalid virtual archive entry path: {entry_name}"));
    }
    let depth_needed = parts.len().saturating_sub(1);
    if depth_needed > 3 {
        return Err(format!(
            "virtual archive entry exceeds maximum nesting depth (3): {entry_name}"
        ));
    }
    let normalized_target = parts.join("::");

    let meta = fs::symlink_metadata(container).map_err(|e| {
        format!(
            "keeper archive container unavailable ({}): {e}",
            container.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!(
            "keeper archive container is not a regular file: {}",
            container.display()
        ));
    }

    let (mtime_sec, mtime_nsec) = crate::dedupe::meta_mtime(&meta);
    let expected = ExpectedFileMeta {
        node_id: crate::tree::NodeId(0),
        size: meta.len(),
        mtime_sec,
        mtime_nsec,
    };
    let budget = RamBudget::new(64u64 * 1024 * 1024);
    let cancel = AtomicBool::new(false);
    let mut buf = vec![0u8; READ_BUFFER_BYTES];

    let (entries, _warnings) = index_archive_file(
        container,
        &expected,
        fmt,
        true,
        depth_needed as u8,
        &budget,
        &cancel,
        &mut buf,
    )
    .map_err(|e| match e {
        ArchiveReadError::Cancelled => "archive verification cancelled".to_string(),
        ArchiveReadError::Mutated => format!(
            "keeper archive container mutated during verification: {}",
            container.display()
        ),
        ArchiveReadError::ParseOrIo(msg) => {
            format!(
                "failed to parse keeper archive {}: {msg}",
                container.display()
            )
        }
    })?;

    entries
        .into_iter()
        .find(|e| e.entry_path == normalized_target)
        .map(|e| (e.uncompressed_size, e.crc32))
        .ok_or_else(|| {
            format!(
                "archive entry '{}' not found in {}",
                entry_name,
                container.display()
            )
        })
}

/// Verifies that `container`'s named `entry_name` exists and matches `target_path`'s
/// exact byte length and streaming CRC32 checksum.
pub fn verify_archive_entry_matches_target(
    container: &Path,
    entry_name: &str,
    target_path: &Path,
) -> Result<(), String> {
    let (expected_len, expected_crc32) = lookup_archive_entry(container, entry_name)?;

    let t_meta = fs::symlink_metadata(target_path).map_err(|e| {
        format!(
            "target file unavailable before mutation ({}): {e}",
            target_path.display()
        )
    })?;
    if t_meta.file_type().is_symlink() || !t_meta.is_file() {
        return Err(format!(
            "target is not a regular file: {}",
            target_path.display()
        ));
    }
    if t_meta.len() != expected_len {
        return Err(format!(
            "target size ({}) differs from archive entry '{}' size ({}) in {}",
            t_meta.len(),
            entry_name,
            expected_len,
            container.display()
        ));
    }

    let mut file = File::open(target_path).map_err(|e| {
        format!(
            "failed to open target file {} for CRC32 verification: {e}",
            target_path.display()
        )
    })?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut total_read = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            format!(
                "failed reading target file {} during CRC32 verification: {e}",
                target_path.display()
            )
        })?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > expected_len {
            return Err(format!(
                "target file {} grew during CRC32 verification",
                target_path.display()
            ));
        }
        hasher.update(&buf[..n]);
    }
    if total_read != expected_len {
        return Err(format!(
            "target file {} shrank during CRC32 verification ({} != {})",
            target_path.display(),
            total_read,
            expected_len
        ));
    }
    let actual_crc32 = hasher.finalize();
    if actual_crc32 != expected_crc32 {
        return Err(format!(
            "CRC32 mismatch between archive entry '{}::{}' ({:08x}) and target {} ({:08x})",
            container.display(),
            entry_name,
            expected_crc32,
            target_path.display(),
            actual_crc32
        ));
    }
    Ok(())
}

/// Runs Tier 4 archive duplicate & X-Ray detection over a scanned snapshot.
pub fn find_archive_duplicates(
    cancel: &AtomicBool,
    snap: &ScanSnapshot,
    params: &ArchiveDedupeParams,
    db: Option<&Database>,
    platform: &dyn PlatformOps,
    on_progress: impl Fn(DedupeProgress) + Send + Sync,
) -> Result<DuplicateReport, String> {
    let started = Instant::now();
    let mut report = DuplicateReport {
        snapshot_id: snap.id.clone(),
        root_path: snap.root_path.clone(),
        scope_path: params.scope_path.clone(),
        min_size_bytes: params.min_size,
        hash_algo: HashAlgo::Blake3,
        mode: DedupeMode::Archive,
        ..Default::default()
    };

    if check_cancelled(cancel, "filtering", 0, 0, 0, "", &on_progress) {
        return Err("archive deduplication cancelled".to_string());
    }

    on_progress(DedupeProgress {
        stage: "filtering".to_string(),
        active: true,
        ..Default::default()
    });

    if snap.tree.is_empty() {
        on_progress(DedupeProgress {
            stage: "complete".to_string(),
            active: false,
            ..Default::default()
        });
        return Ok(report);
    }

    let scan_root = lexical_clean(Path::new(&snap.root_path));
    let whole_only = params.archive_mode == ArchiveMode::WholeOnly;
    let deep_stream = params.archive_mode == ArchiveMode::DeepStream;
    let min_size = params.min_size;
    let (examined, scoped_files) = collect_matching_files(
        &snap.tree,
        &scan_root,
        params.scope_path.as_deref(),
        params.ignore_eadir,
        params.include_recycle,
        |name_bytes, size| {
            if size == 0 {
                return false;
            }
            let fmt = std::str::from_utf8(name_bytes)
                .ok()
                .and_then(detect_archive_format);
            if whole_only {
                fmt.is_some() && size >= min_size
            } else {
                fmt.is_some_and(|f| deep_stream || f.is_header_xray_supported()) || size >= min_size
            }
        },
    );
    report.files_examined = examined;

    match params.archive_mode {
        ArchiveMode::WholeOnly => run_whole_archive_dedupe(
            cancel,
            scoped_files,
            params,
            db,
            platform,
            report,
            started,
            &on_progress,
        ),
        ArchiveMode::HeaderCrcXray | ArchiveMode::DeepStream => run_xray_archive_dedupe(
            cancel,
            scoped_files,
            params,
            db,
            platform,
            report,
            started,
            &on_progress,
        ),
    }
}

fn check_cancelled(
    cancel: &AtomicBool,
    stage: &str,
    files_done: u64,
    files_total: u64,
    bytes_hashed: u64,
    pool_mode: &str,
    on_progress: &impl Fn(DedupeProgress),
) -> bool {
    if cancel.load(Ordering::Acquire) {
        on_progress(DedupeProgress {
            stage: stage.to_string(),
            files_done,
            files_total,
            bytes_hashed,
            pool_mode: pool_mode.to_string(),
            active: false,
            error: "cancelled".to_string(),
        });
        return true;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn run_whole_archive_dedupe(
    cancel: &AtomicBool,
    mut scoped_files: Vec<FileEntry>,
    params: &ArchiveDedupeParams,
    db: Option<&Database>,
    platform: &dyn PlatformOps,
    mut report: DuplicateReport,
    started: Instant,
    on_progress: &(impl Fn(DedupeProgress) + Send + Sync),
) -> Result<DuplicateReport, String> {
    let mut size_buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    for (idx, f) in scoped_files.iter().enumerate() {
        if detect_archive_format(&f.name).is_some()
            && f.scan_size >= params.min_size
            && f.scan_size > 0
        {
            size_buckets.entry(f.scan_size).or_default().push(idx);
        }
    }
    size_buckets.retain(|_, v| v.len() >= 2);

    on_progress(DedupeProgress {
        stage: "inspecting".to_string(),
        active: true,
        ..Default::default()
    });

    let mut verified_by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut inode_allocated: HashMap<(u64, u64), u64> = HashMap::new();
    for (size, candidates) in size_buckets {
        if check_cancelled(cancel, "inspecting", 0, 0, 0, "", on_progress) {
            return Err("archive deduplication cancelled".to_string());
        }
        let mut by_inode: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
        for idx in candidates {
            let f = &mut scoped_files[idx];
            if !verify_file_lstat(f) {
                continue;
            }
            let key = (f.lstat_dev, f.lstat_ino);
            inode_allocated
                .entry(key)
                .and_modify(|a| *a = (*a).max(f.allocated))
                .or_insert(f.allocated);
            by_inode.entry(key).or_default().push(idx);
        }
        if by_inode.len() < 2 {
            continue;
        }
        let mut reps = Vec::with_capacity(by_inode.len());
        for (_, mut group) in by_inode {
            group.sort_by(|&a, &b| compare_file_preference(&scoped_files[a], &scoped_files[b]));
            reps.push(group[0]);
        }
        verified_by_size.insert(size, reps);
    }

    let idx_by_node: HashMap<_, _> = scoped_files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.node_id, i))
        .collect();

    let mut digests: HashMap<usize, String> = HashMap::new();
    let mut pending_db_rows: Vec<CachedHashRow> = Vec::new();
    let mut stage3a_items: Vec<(ScheduledFile, ExpectedFileMeta)> = Vec::new();
    let mut stage3b_items: Vec<(ScheduledFile, ExpectedFileMeta)> = Vec::new();

    for reps in verified_by_size.values() {
        let mut uncached = Vec::new();
        for &idx in reps {
            let f = &scoped_files[idx];
            if let Some(d) = lookup_cached_digest(
                &f.path,
                f.scan_size,
                f.scan_mtime_sec,
                f.scan_mtime_nsec,
                HashAlgo::Blake3,
                false,
                db,
                &mut pending_db_rows,
            ) {
                digests.insert(idx, d);
            } else {
                uncached.push(idx);
            }
        }
        if uncached.is_empty() {
            continue;
        }
        let had_cached = uncached.len() < reps.len();
        for idx in uncached {
            let f = &scoped_files[idx];
            let sched = ScheduledFile {
                path: f.path.clone(),
                dev: f.lstat_dev,
                ino: f.lstat_ino,
                size: f.scan_size,
            };
            let meta = ExpectedFileMeta {
                node_id: f.node_id,
                size: f.scan_size,
                mtime_sec: f.scan_mtime_sec,
                mtime_nsec: f.scan_mtime_nsec,
            };
            if had_cached {
                stage3b_items.push((sched, meta));
            } else {
                stage3a_items.push((sched, meta));
            }
        }
    }

    let scheduler = IoScheduler::new(platform, cancel);
    let mut bytes_hashed = 0u64;
    let mut last_pool_mode = String::new();

    if !stage3a_items.is_empty() {
        let sched_list: Vec<ScheduledFile> = stage3a_items.iter().map(|(s, _)| s.clone()).collect();
        let pool_mode = scheduler.classify_pool_mode(&sched_list);
        last_pool_mode = pool_mode.as_str().to_string();
        let meta_by_path: HashMap<PathBuf, ExpectedFileMeta> = stage3a_items
            .iter()
            .map(|(s, m)| (s.path.clone(), *m))
            .collect();

        let partial_outcomes = scheduler
            .execute_reads(sched_list, |item, buf| {
                let meta = meta_by_path[&item.path];
                (meta, partial_hash_file(item, &meta, cancel, buf))
            })
            .map_err(|Cancelled| "archive deduplication cancelled".to_string())?;

        let mut partial_buckets: HashMap<(u64, u128), Vec<(ScheduledFile, ExpectedFileMeta)>> =
            HashMap::new();
        for (meta, res) in partial_outcomes {
            match res {
                Ok(h) => {
                    let Some(&idx) = idx_by_node.get(&meta.node_id) else {
                        continue;
                    };
                    let f = &scoped_files[idx];
                    partial_buckets.entry((f.scan_size, h)).or_default().push((
                        ScheduledFile {
                            path: f.path.clone(),
                            dev: f.lstat_dev,
                            ino: f.lstat_ino,
                            size: f.scan_size,
                        },
                        meta,
                    ));
                }
                Err(ReadFailure::Cancelled) => {
                    return Err("archive deduplication cancelled".to_string());
                }
                Err(ReadFailure::Mutated | ReadFailure::IoError) => {}
            }
        }
        for (_, bucket) in partial_buckets {
            if bucket.len() >= 2 {
                stage3b_items.extend(bucket);
            }
        }
    }

    let mut files_hashed = 0usize;
    if !stage3b_items.is_empty() {
        let sched_list: Vec<ScheduledFile> = stage3b_items.iter().map(|(s, _)| s.clone()).collect();
        let pool_mode = scheduler.classify_pool_mode(&sched_list);
        last_pool_mode = pool_mode.as_str().to_string();
        let total = sched_list.len() as u64;
        let meta_by_path: HashMap<PathBuf, ExpectedFileMeta> = stage3b_items
            .iter()
            .map(|(s, m)| (s.path.clone(), *m))
            .collect();

        on_progress(DedupeProgress {
            stage: "full_hash".to_string(),
            files_done: 0,
            files_total: total,
            bytes_hashed,
            pool_mode: last_pool_mode.clone(),
            active: true,
            error: String::new(),
        });

        let outcomes = scheduler
            .execute_reads(sched_list, |item, buf| {
                let meta = meta_by_path[&item.path];
                (
                    meta,
                    full_hash_file(item, &meta, HashAlgo::Blake3, cancel, buf),
                )
            })
            .map_err(|Cancelled| "archive deduplication cancelled".to_string())?;

        for (meta, res) in outcomes {
            match res {
                Ok(digest) => {
                    let Some(&idx) = idx_by_node.get(&meta.node_id) else {
                        continue;
                    };
                    files_hashed += 1;
                    bytes_hashed = bytes_hashed.saturating_add(meta.size);
                    digests.insert(idx, digest.clone());
                    pending_db_rows.push(CachedHashRow {
                        path: scoped_files[idx].path.to_string_lossy().into_owned(),
                        size: meta.size,
                        mtime_sec: meta.mtime_sec,
                        mtime_nsec: meta.mtime_nsec,
                        algo: HashAlgo::Blake3.as_str().to_string(),
                        digest,
                    });
                    if pending_db_rows.len() >= DB_BATCH_SIZE {
                        flush_db_cache(db, &mut pending_db_rows);
                    }
                }
                Err(ReadFailure::Cancelled) => {
                    return Err("archive deduplication cancelled".to_string());
                }
                Err(ReadFailure::Mutated | ReadFailure::IoError) => {}
            }
        }
        flush_db_cache(db, &mut pending_db_rows);
    }
    flush_db_cache(db, &mut pending_db_rows);

    let mut groups_map: HashMap<(String, u64), Vec<usize>> = HashMap::new();
    for (idx, digest) in digests {
        let size = scoped_files[idx].scan_size;
        groups_map.entry((digest, size)).or_default().push(idx);
    }

    let mut extent_cache: HashMap<PathBuf, ExtentSummary> = HashMap::new();
    let mut groups = Vec::new();
    for ((digest, size), mut indices) in groups_map {
        if indices.len() < 2 {
            continue;
        }
        indices.sort_by(|&a, &b| compare_file_preference(&scoped_files[a], &scoped_files[b]));
        let ext_summaries: Vec<ExtentSummary> = indices
            .iter()
            .map(|&idx| {
                let f = &scoped_files[idx];
                inspect_cached_extent(platform, &mut extent_cache, &f.path, f.scan_size)
            })
            .collect();
        let already_reflinked = ext_summaries.first().is_some_and(|first| {
            first.extent_digest.is_some()
                && first.shared_bytes >= size
                && ext_summaries
                    .iter()
                    .all(|s| s.extent_digest == first.extent_digest && s.shared_bytes >= size)
        });
        let items: Vec<DuplicateItem> = indices
            .iter()
            .enumerate()
            .map(|(i, &idx)| {
                let f = &scoped_files[idx];
                let allocated = inode_allocated
                    .get(&(f.lstat_dev, f.lstat_ino))
                    .copied()
                    .unwrap_or(f.allocated);
                DuplicateItem {
                    path: f.path.to_string_lossy().into_owned(),
                    name: f.name.clone(),
                    size: f.scan_size,
                    allocated,
                    mtime: f.scan_mtime_sec,
                    dev: f.lstat_dev,
                    ino: f.lstat_ino,
                    shared_extents: ext_summaries.get(i).is_some_and(|s| s.shared_bytes > 0),
                    in_recycle: f.in_recycle,
                    is_keeper: i == 0,
                    locked_keeper: false,
                    ..Default::default()
                }
            })
            .collect();

        let copy_count = items.len() as u64;
        let reclaimable_bytes = size.saturating_mul(copy_count.saturating_sub(1));
        let physical_reclaimable_bytes = if already_reflinked {
            0
        } else {
            ext_summaries
                .iter()
                .skip(1)
                .map(|s| s.physical_non_shared.min(size))
                .sum()
        };
        let short_hash = &digest[..digest.len().min(16)];
        groups.push(DuplicateGroup {
            id: format!("file:{size}:{short_hash}"),
            kind: DedupeGroupKind::File,
            hash: digest,
            size,
            reclaimable_bytes,
            physical_reclaimable_bytes,
            already_reflinked,
            items,
            mode: DedupeMode::Archive,
            ..Default::default()
        });
    }

    groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.hash.cmp(&b.hash))
    });

    report.file_groups_count = groups.len();
    report.groups_count = groups.len();
    report.duplicate_files_count = groups.iter().map(|g| g.items.len().saturating_sub(1)).sum();
    report.reclaimable_bytes = groups.iter().map(|g| g.reclaimable_bytes).sum();
    report.physical_reclaimable_bytes = groups.iter().map(|g| g.physical_reclaimable_bytes).sum();
    report.files_hashed = files_hashed;
    report.duration_secs = started.elapsed().as_secs_f64();
    report.groups = groups;

    on_progress(DedupeProgress {
        stage: "complete".to_string(),
        files_done: files_hashed as u64,
        files_total: files_hashed as u64,
        bytes_hashed,
        pool_mode: last_pool_mode,
        active: false,
        error: String::new(),
    });

    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn run_xray_archive_dedupe(
    cancel: &AtomicBool,
    scoped_files: Vec<FileEntry>,
    params: &ArchiveDedupeParams,
    db: Option<&Database>,
    platform: &dyn PlatformOps,
    mut report: DuplicateReport,
    started: Instant,
    on_progress: &(impl Fn(DedupeProgress) + Send + Sync),
) -> Result<DuplicateReport, String> {
    let deep_stream = params.archive_mode == ArchiveMode::DeepStream;
    let max_nested_depth = params.effective_nested_depth();
    let max_ram_bytes = params
        .effective_max_archive_ram_mb()
        .saturating_mul(1024 * 1024);
    let ram_budget = RamBudget::new(max_ram_bytes);

    let mut archive_files: Vec<(FileEntry, ArchiveFormat)> = Vec::new();
    let mut unpacked_files: Vec<FileEntry> = Vec::new();
    for mut f in scoped_files {
        if let Some(fmt) = detect_archive_format(&f.name) {
            let include_fmt = if deep_stream {
                true
            } else {
                fmt.is_header_xray_supported()
            };
            if include_fmt && f.scan_size > 0 && verify_file_lstat(&mut f) {
                archive_files.push((f, fmt));
            }
        } else if f.scan_size >= params.min_size && f.scan_size > 0 {
            unpacked_files.push(f);
        }
    }

    on_progress(DedupeProgress {
        stage: "archive_xray".to_string(),
        files_done: 0,
        files_total: archive_files.len() as u64,
        active: true,
        ..Default::default()
    });

    let mut indexed_entries: Vec<IndexedArchiveEntry> = Vec::new();
    let mut to_read_archives: Vec<(usize, ScheduledFile, ExpectedFileMeta, ArchiveFormat)> =
        Vec::new();

    for (arch_idx, (f, fmt)) in archive_files.iter().enumerate() {
        if check_cancelled(
            cancel,
            "archive_xray",
            arch_idx as u64,
            archive_files.len() as u64,
            0,
            "",
            on_progress,
        ) {
            return Err("archive deduplication cancelled".to_string());
        }
        let path_str = f.path.to_string_lossy().into_owned();
        let required_depth = if deep_stream { max_nested_depth } else { 0 };
        if let Some(database) = db
            && let Ok(Some(cached_rows)) = database.get_cached_archive_entries(
                &path_str,
                f.scan_size,
                f.scan_mtime_sec,
                f.scan_mtime_nsec,
            )
            && cached_rows
                .iter()
                .all(|r| r.indexed_depth >= required_depth)
        {
            for row in cached_rows {
                if row.depth <= required_depth
                    && row.uncompressed_size >= params.min_size
                    && row.uncompressed_size > 0
                {
                    indexed_entries.push(IndexedArchiveEntry {
                        archive_path: path_str.clone(),
                        archive_mtime_sec: f.scan_mtime_sec,
                        archive_dev: f.lstat_dev,
                        archive_ino: f.lstat_ino,
                        archive_in_recycle: f.in_recycle,
                        entry_path: row.entry_path,
                        uncompressed_size: row.uncompressed_size,
                        crc32: row.crc32,
                    });
                }
            }
            continue;
        }

        to_read_archives.push((
            arch_idx,
            ScheduledFile {
                path: f.path.clone(),
                dev: f.lstat_dev,
                ino: f.lstat_ino,
                size: f.scan_size,
            },
            ExpectedFileMeta {
                node_id: f.node_id,
                size: f.scan_size,
                mtime_sec: f.scan_mtime_sec,
                mtime_nsec: f.scan_mtime_nsec,
            },
            *fmt,
        ));
    }

    let scheduler = IoScheduler::new(platform, cancel);
    let mut last_pool_mode = String::new();

    if !to_read_archives.is_empty() {
        let sched_list: Vec<ScheduledFile> = to_read_archives
            .iter()
            .map(|(_, s, _, _)| s.clone())
            .collect();
        let pool_mode = scheduler.classify_pool_mode(&sched_list);
        last_pool_mode = pool_mode.as_str().to_string();
        let meta_by_path: HashMap<PathBuf, (usize, ExpectedFileMeta, ArchiveFormat)> =
            to_read_archives
                .into_iter()
                .map(|(arch_idx, s, m, fmt)| (s.path.clone(), (arch_idx, m, fmt)))
                .collect();

        let done_counter = AtomicUsize::new(0);
        let total = sched_list.len() as u64;

        let parsed_outcomes = scheduler
            .execute_reads(sched_list, |item, buf| {
                let (arch_idx, expected, fmt) = meta_by_path[&item.path];
                let res = index_archive_file(
                    &item.path,
                    &expected,
                    fmt,
                    deep_stream,
                    max_nested_depth,
                    &ram_budget,
                    cancel,
                    buf,
                );
                let done_now = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if done_now == total as usize || done_now.is_multiple_of(16) {
                    on_progress(DedupeProgress {
                        stage: "archive_xray".to_string(),
                        files_done: done_now as u64,
                        files_total: total,
                        bytes_hashed: 0,
                        pool_mode: last_pool_mode.clone(),
                        active: true,
                        error: String::new(),
                    });
                }
                (arch_idx, res)
            })
            .map_err(|Cancelled| "archive deduplication cancelled".to_string())?;

        let mut pending_archive_batches: Vec<(String, Vec<ArchiveEntryRow>)> = Vec::new();
        for (arch_idx, outcome) in parsed_outcomes {
            let (f, _) = &archive_files[arch_idx];
            let path_str = f.path.to_string_lossy().into_owned();
            match outcome {
                Ok((parsed, mut warnings)) => {
                    report.warnings.append(&mut warnings);
                    let indexed_depth_val = if deep_stream { max_nested_depth } else { 0 };
                    if let Some(database) = db
                        && !parsed.is_empty()
                    {
                        let db_rows: Vec<ArchiveEntryRow> = parsed
                            .iter()
                            .map(|e| ArchiveEntryRow {
                                archive_path: path_str.clone(),
                                archive_size: f.scan_size,
                                archive_mtime_sec: f.scan_mtime_sec,
                                archive_mtime_nsec: f.scan_mtime_nsec,
                                entry_path: e.entry_path.clone(),
                                uncompressed_size: e.uncompressed_size,
                                crc32: e.crc32,
                                block_offset: e.block_offset,
                                depth: e.depth,
                                indexed_depth: indexed_depth_val,
                            })
                            .collect();
                        pending_archive_batches.push((path_str.clone(), db_rows));
                        if pending_archive_batches.len() >= ARCHIVE_DB_BATCH_SIZE {
                            let refs: Vec<(&str, &[ArchiveEntryRow])> = pending_archive_batches
                                .iter()
                                .map(|(p, r)| (p.as_str(), r.as_slice()))
                                .collect();
                            let _ = database.put_cached_archive_entries_batch(&refs);
                            pending_archive_batches.clear();
                        }
                    }
                    for e in parsed {
                        if e.uncompressed_size >= params.min_size && e.uncompressed_size > 0 {
                            indexed_entries.push(IndexedArchiveEntry {
                                archive_path: path_str.clone(),
                                archive_mtime_sec: f.scan_mtime_sec,
                                archive_dev: f.lstat_dev,
                                archive_ino: f.lstat_ino,
                                archive_in_recycle: f.in_recycle,
                                entry_path: e.entry_path,
                                uncompressed_size: e.uncompressed_size,
                                crc32: e.crc32,
                            });
                        }
                    }
                }
                Err(ArchiveReadError::Cancelled) => {
                    return Err("archive deduplication cancelled".to_string());
                }
                Err(ArchiveReadError::Mutated) => {
                    report
                        .warnings
                        .push(format!("skipped archive mutated during read: {path_str}"));
                }
                Err(ArchiveReadError::ParseOrIo(msg)) => {
                    report
                        .warnings
                        .push(format!("archive parse warning for {path_str}: {msg}"));
                }
            }
        }
        if !pending_archive_batches.is_empty()
            && let Some(database) = db
        {
            let refs: Vec<(&str, &[ArchiveEntryRow])> = pending_archive_batches
                .iter()
                .map(|(p, r)| (p.as_str(), r.as_slice()))
                .collect();
            let _ = database.put_cached_archive_entries_batch(&refs);
        }
    }

    // Collect distinct archived uncompressed sizes >= min_size for lazy unpacked CRC32 filtering.
    let target_sizes: HashSet<u64> = indexed_entries
        .iter()
        .map(|e| e.uncompressed_size)
        .collect();

    let mut unpacked_by_inode: HashMap<(u64, u64), Vec<FileEntry>> = HashMap::new();
    for mut f in unpacked_files {
        if !target_sizes.contains(&f.scan_size) {
            continue;
        }
        if !verify_file_lstat(&mut f) {
            continue;
        }
        unpacked_by_inode
            .entry((f.lstat_dev, f.lstat_ino))
            .or_default()
            .push(f);
    }

    let mut unpacked_reps: Vec<FileEntry> = unpacked_by_inode
        .into_values()
        .map(|mut grp| {
            grp.sort_by(compare_file_preference);
            grp.into_iter().next().unwrap()
        })
        .collect();
    unpacked_reps.sort_by(compare_file_preference);

    let mut files_hashed = 0usize;
    let mut bytes_hashed = 0u64;
    let mut unpacked_crcs: Vec<UnpackedCrcCandidate> = Vec::new();

    if !unpacked_reps.is_empty() {
        let sched_list: Vec<ScheduledFile> = unpacked_reps
            .iter()
            .map(|f| ScheduledFile {
                path: f.path.clone(),
                dev: f.lstat_dev,
                ino: f.lstat_ino,
                size: f.scan_size,
            })
            .collect();
        let pool_mode = scheduler.classify_pool_mode(&sched_list);
        last_pool_mode = pool_mode.as_str().to_string();
        let total = sched_list.len() as u64;
        let rep_by_path: HashMap<PathBuf, FileEntry> = unpacked_reps
            .into_iter()
            .map(|f| (f.path.clone(), f))
            .collect();

        on_progress(DedupeProgress {
            stage: "crc32_match".to_string(),
            files_done: 0,
            files_total: total,
            bytes_hashed: 0,
            pool_mode: last_pool_mode.clone(),
            active: true,
            error: String::new(),
        });

        let done_counter = AtomicUsize::new(0);
        let outcomes = scheduler
            .execute_reads(sched_list, |item, buf| {
                let f = &rep_by_path[&item.path];
                let expected = ExpectedFileMeta {
                    node_id: f.node_id,
                    size: f.scan_size,
                    mtime_sec: f.scan_mtime_sec,
                    mtime_nsec: f.scan_mtime_nsec,
                };
                let res = compute_file_crc32(&item.path, &expected, cancel, buf);
                let done_now = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if done_now == total as usize || done_now.is_multiple_of(64) {
                    on_progress(DedupeProgress {
                        stage: "crc32_match".to_string(),
                        files_done: done_now as u64,
                        files_total: total,
                        bytes_hashed: 0,
                        pool_mode: last_pool_mode.clone(),
                        active: true,
                        error: String::new(),
                    });
                }
                (item.path.clone(), res)
            })
            .map_err(|Cancelled| "archive deduplication cancelled".to_string())?;

        for (path, res) in outcomes {
            match res {
                Ok(crc32) => {
                    let f = rep_by_path[&path].clone();
                    files_hashed += 1;
                    bytes_hashed = bytes_hashed.saturating_add(f.scan_size);
                    unpacked_crcs.push(UnpackedCrcCandidate { file: f, crc32 });
                }
                Err(ReadFailure::Cancelled) => {
                    return Err("archive deduplication cancelled".to_string());
                }
                Err(ReadFailure::Mutated | ReadFailure::IoError) => {}
            }
        }
    }

    #[derive(Default)]
    struct MatchBucket {
        archives: Vec<IndexedArchiveEntry>,
        unpacked: Vec<FileEntry>,
    }

    let mut buckets: HashMap<(u64, u32), MatchBucket> = HashMap::new();
    for entry in indexed_entries {
        buckets
            .entry((entry.uncompressed_size, entry.crc32))
            .or_default()
            .archives
            .push(entry);
    }
    for cand in unpacked_crcs {
        if let Some(bucket) = buckets.get_mut(&(cand.file.scan_size, cand.crc32)) {
            bucket.unpacked.push(cand.file);
        }
    }

    let mut extent_cache: HashMap<PathBuf, ExtentSummary> = HashMap::new();
    let mut groups = Vec::new();

    for ((size, crc32), mut bucket) in buckets {
        if bucket.archives.is_empty() || bucket.archives.len() + bucket.unpacked.len() < 2 {
            continue;
        }

        bucket.archives.sort_by(|a, b| {
            a.archive_in_recycle
                .cmp(&b.archive_in_recycle)
                .then_with(|| a.archive_mtime_sec.cmp(&b.archive_mtime_sec))
                .then_with(|| a.archive_path.cmp(&b.archive_path))
                .then_with(|| a.entry_path.cmp(&b.entry_path))
        });
        bucket.unpacked.sort_by(compare_file_preference);

        let mut items = Vec::with_capacity(bucket.archives.len() + bucket.unpacked.len());
        for arch in &bucket.archives {
            let entry_name = arch
                .entry_path
                .rsplit(['/', ':'])
                .find(|s| !s.is_empty())
                .unwrap_or(&arch.entry_path)
                .to_string();
            items.push(DuplicateItem {
                path: format!("{}::{}", arch.archive_path, arch.entry_path),
                name: entry_name,
                size,
                allocated: 0,
                mtime: arch.archive_mtime_sec,
                dev: arch.archive_dev,
                ino: arch.archive_ino,
                shared_extents: false,
                in_recycle: arch.archive_in_recycle,
                is_keeper: items.is_empty(),
                locked_keeper: true,
                virtual_archive_entry: true,
                archive_container: Some(arch.archive_path.clone()),
                ..Default::default()
            });
        }

        let mut physical_reclaimable = 0u64;
        for f in &bucket.unpacked {
            let ext = inspect_cached_extent(platform, &mut extent_cache, &f.path, f.scan_size);
            physical_reclaimable =
                physical_reclaimable.saturating_add(ext.physical_non_shared.min(size));
            items.push(DuplicateItem {
                path: f.path.to_string_lossy().into_owned(),
                name: f.name.clone(),
                size: f.scan_size,
                allocated: f.allocated,
                mtime: f.scan_mtime_sec,
                dev: f.lstat_dev,
                ino: f.lstat_ino,
                shared_extents: ext.shared_bytes > 0,
                in_recycle: f.in_recycle,
                is_keeper: false,
                locked_keeper: false,
                virtual_archive_entry: false,
                archive_container: None,
                ..Default::default()
            });
        }

        let copy_count = items.len() as u64;
        let reclaimable_bytes = size.saturating_mul(copy_count.saturating_sub(1));
        groups.push(DuplicateGroup {
            id: format!("archive:{size}:{crc32:08x}"),
            kind: DedupeGroupKind::ArchiveEntry,
            hash: format!("crc32:{crc32:08x}"),
            size,
            reclaimable_bytes,
            physical_reclaimable_bytes: physical_reclaimable,
            already_reflinked: false,
            items,
            mode: DedupeMode::Archive,
            ..Default::default()
        });
    }

    groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.hash.cmp(&b.hash))
    });

    report.file_groups_count = groups.len();
    report.groups_count = groups.len();
    report.duplicate_files_count = groups.iter().map(|g| g.items.len().saturating_sub(1)).sum();
    report.reclaimable_bytes = groups.iter().map(|g| g.reclaimable_bytes).sum();
    report.physical_reclaimable_bytes = groups.iter().map(|g| g.physical_reclaimable_bytes).sum();
    report.files_hashed = files_hashed;
    report.duration_secs = started.elapsed().as_secs_f64();
    report.groups = groups;

    on_progress(DedupeProgress {
        stage: "complete".to_string(),
        files_done: files_hashed as u64,
        files_total: files_hashed as u64,
        bytes_hashed,
        pool_mode: last_pool_mode,
        active: false,
        error: String::new(),
    });

    Ok(report)
}

fn compute_file_crc32(
    path: &Path,
    expected: &ExpectedFileMeta,
    cancel: &AtomicBool,
    buf: &mut [u8],
) -> Result<u32, ReadFailure> {
    if cancel.load(Ordering::Acquire) {
        return Err(ReadFailure::Cancelled);
    }
    let mut f = File::open(path).map_err(|_| ReadFailure::IoError)?;
    if !fstat_matches(&f, expected) {
        return Err(ReadFailure::Mutated);
    }

    let mut hasher = crc32fast::Hasher::new();
    let mut total_read = 0u64;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(ReadFailure::Cancelled);
        }
        let n = f.read(buf).map_err(|_| ReadFailure::IoError)?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > expected.size {
            return Err(ReadFailure::Mutated);
        }
        hasher.update(&buf[..n]);
    }
    if total_read != expected.size || !fstat_matches(&f, expected) {
        return Err(ReadFailure::Mutated);
    }
    Ok(hasher.finalize())
}

enum ArchiveReadError {
    Cancelled,
    Mutated,
    ParseOrIo(String),
}

#[allow(clippy::too_many_arguments)]
fn index_archive_file(
    path: &Path,
    expected: &ExpectedFileMeta,
    fmt: ArchiveFormat,
    deep_stream: bool,
    max_nested_depth: u8,
    budget: &RamBudget,
    cancel: &AtomicBool,
    buf: &mut [u8],
) -> Result<(Vec<ParsedArchiveEntry>, Vec<String>), ArchiveReadError> {
    if cancel.load(Ordering::Acquire) {
        return Err(ArchiveReadError::Cancelled);
    }
    let mut file = File::open(path).map_err(|e| ArchiveReadError::ParseOrIo(e.to_string()))?;
    if !fstat_matches(&file, expected) {
        return Err(ArchiveReadError::Mutated);
    }

    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let nested_cap = if deep_stream { max_nested_depth } else { 0 };

    let res = match fmt {
        ArchiveFormat::Zip => parse_zip_reader(
            &mut file,
            "",
            0,
            nested_cap,
            budget,
            cancel,
            &mut entries,
            &mut warnings,
        ),
        ArchiveFormat::SevenZ => {
            parse_7z_reader(&mut file, budget, cancel, &mut entries, &mut warnings)
        }
        ArchiveFormat::Rar => {
            parse_rar_reader(&mut file, budget, cancel, &mut entries, &mut warnings)
        }
        fmt if fmt.is_tar_family() => index_tar_file(
            &mut file,
            fmt,
            "",
            0,
            nested_cap,
            budget,
            cancel,
            buf,
            &mut entries,
            &mut warnings,
        ),
        _ => Ok(()),
    };

    if cancel.load(Ordering::Acquire) {
        return Err(ArchiveReadError::Cancelled);
    }
    if !fstat_matches(&file, expected) {
        return Err(ArchiveReadError::Mutated);
    }

    match res {
        Ok(()) => Ok((entries, warnings)),
        Err(e) => {
            if entries.is_empty() {
                Err(ArchiveReadError::ParseOrIo(e))
            } else {
                warnings.push(e);
                Ok((entries, warnings))
            }
        }
    }
}

fn normalize_entry_path(raw: &str) -> String {
    let mut s = raw.replace('\\', "/");
    loop {
        if let Some(rest) = s.strip_prefix("./") {
            s = rest.to_string();
        } else if let Some(rest) = s.strip_prefix('/') {
            s = rest.to_string();
        } else {
            break;
        }
    }
    s
}

// ---------------------------------------------------------------------------
// Clean-room ZIP (ZIP32 + ZIP64) Central Directory X-Ray Parser
// ---------------------------------------------------------------------------

struct ZipCdEntry {
    entry_path: String,
    compression_method: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

#[allow(clippy::too_many_arguments)]
fn parse_zip_reader<R: Read + Seek>(
    reader: &mut R,
    prefix: &str,
    depth: u8,
    max_nested_depth: u8,
    budget: &RamBudget,
    cancel: &AtomicBool,
    out: &mut Vec<ParsedArchiveEntry>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let file_len = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("zip seek end failed: {e}"))?;
    if file_len < 22 {
        return Err("zip file smaller than minimum EOCD".to_string());
    }

    let tail_len = file_len.min(22 + 65_535) as usize;
    let tail_start = file_len - tail_len as u64;
    reader
        .seek(SeekFrom::Start(tail_start))
        .map_err(|e| format!("zip seek tail failed: {e}"))?;
    let mut tail = vec![0u8; tail_len];
    reader
        .read_exact(&mut tail)
        .map_err(|e| format!("zip read tail failed: {e}"))?;

    let mut eocd_pos: Option<usize> = None;
    let max_pos = tail.len() - 22;
    for pos in (0..=max_pos).rev() {
        if tail[pos..pos + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment_len = u16::from_le_bytes([tail[pos + 20], tail[pos + 21]]) as usize;
            if pos + 22 + comment_len == tail.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let eocd_tail_off = eocd_pos.ok_or_else(|| "zip EOCD signature not found".to_string())?;
    let eocd_file_off = tail_start + eocd_tail_off as u64;

    let total_entries_16 =
        u16::from_le_bytes([tail[eocd_tail_off + 10], tail[eocd_tail_off + 11]]) as u64;
    let cd_size_32 = u32::from_le_bytes(
        tail[eocd_tail_off + 12..eocd_tail_off + 16]
            .try_into()
            .unwrap(),
    ) as u64;
    let cd_off_32 = u32::from_le_bytes(
        tail[eocd_tail_off + 16..eocd_tail_off + 20]
            .try_into()
            .unwrap(),
    ) as u64;

    let mut total_entries = total_entries_16;
    let mut cd_size = cd_size_32;
    let mut cd_offset = cd_off_32;

    // Check ZIP64 End of Central Directory Locator (20 bytes right before EOCD).
    if eocd_file_off >= 20 {
        let mut loc = [0u8; 20];
        reader
            .seek(SeekFrom::Start(eocd_file_off - 20))
            .map_err(|e| format!("zip64 locator seek failed: {e}"))?;
        reader
            .read_exact(&mut loc)
            .map_err(|e| format!("zip64 locator read failed: {e}"))?;
        if loc[0..4] == [0x50, 0x4b, 0x06, 0x07] {
            let zip64_eocd_off = u64::from_le_bytes(loc[8..16].try_into().unwrap());
            let Some(z64_end) = zip64_eocd_off.checked_add(56) else {
                return Err("zip64 EOCD offset overflow".to_string());
            };
            if z64_end > file_len {
                return Err("zip64 EOCD offset out of bounds".to_string());
            }
            let mut z64 = [0u8; 56];
            reader
                .seek(SeekFrom::Start(zip64_eocd_off))
                .map_err(|e| format!("zip64 EOCD seek failed: {e}"))?;
            reader
                .read_exact(&mut z64)
                .map_err(|e| format!("zip64 EOCD read failed: {e}"))?;
            if z64[0..4] != [0x50, 0x4b, 0x06, 0x06] {
                return Err("invalid zip64 EOCD signature".to_string());
            }
            total_entries = u64::from_le_bytes(z64[32..40].try_into().unwrap());
            cd_size = u64::from_le_bytes(z64[40..48].try_into().unwrap());
            cd_offset = u64::from_le_bytes(z64[48..56].try_into().unwrap());
        }
    }

    let Some(cd_end) = cd_offset.checked_add(cd_size) else {
        return Err("zip Central Directory offset overflow".to_string());
    };
    if cd_end > file_len {
        return Err("zip Central Directory extends past EOF".to_string());
    }

    reader
        .seek(SeekFrom::Start(cd_offset))
        .map_err(|e| format!("zip CD seek failed: {e}"))?;
    let mut cd_reader = BufReader::with_capacity(READ_BUFFER_BYTES, reader.take(cd_size));

    let mut nested_candidates: Vec<ZipCdEntry> = Vec::new();
    let mut bytes_consumed = 0u64;
    let mut count = 0u64;

    while count < total_entries && bytes_consumed + 46 <= cd_size {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".to_string());
        }
        let mut hdr = [0u8; 46];
        cd_reader
            .read_exact(&mut hdr)
            .map_err(|e| format!("zip CD header read failed: {e}"))?;
        if hdr[0..4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err("invalid zip Central Directory File Header signature".to_string());
        }

        let method = u16::from_le_bytes([hdr[10], hdr[11]]);
        let crc32 = u32::from_le_bytes(hdr[16..20].try_into().unwrap());
        let comp_32 = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as u64;
        let uncomp_32 = u32::from_le_bytes(hdr[24..28].try_into().unwrap()) as u64;
        let name_len = u16::from_le_bytes([hdr[28], hdr[29]]) as usize;
        let extra_len = u16::from_le_bytes([hdr[30], hdr[31]]) as usize;
        let comment_len = u16::from_le_bytes([hdr[32], hdr[33]]) as usize;
        let lfh_32 = u32::from_le_bytes(hdr[42..46].try_into().unwrap()) as u64;

        let mut name_buf = vec![0u8; name_len];
        cd_reader
            .read_exact(&mut name_buf)
            .map_err(|e| format!("zip entry name read failed: {e}"))?;
        let mut extra_buf = vec![0u8; extra_len];
        cd_reader
            .read_exact(&mut extra_buf)
            .map_err(|e| format!("zip entry extra read failed: {e}"))?;
        if comment_len > 0 {
            io::copy(
                &mut cd_reader.by_ref().take(comment_len as u64),
                &mut io::sink(),
            )
            .map_err(|e| format!("zip entry comment skip failed: {e}"))?;
        }

        bytes_consumed += 46 + (name_len + extra_len + comment_len) as u64;
        count += 1;

        let mut compressed_size = comp_32;
        let mut uncompressed_size = uncomp_32;
        let mut local_header_offset = lfh_32;

        if comp_32 == 0xFFFF_FFFF || uncomp_32 == 0xFFFF_FFFF || lfh_32 == 0xFFFF_FFFF {
            parse_zip64_extra(
                &extra_buf,
                uncomp_32 == 0xFFFF_FFFF,
                comp_32 == 0xFFFF_FFFF,
                lfh_32 == 0xFFFF_FFFF,
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_header_offset,
            );
        }

        let raw_name = String::from_utf8_lossy(&name_buf);
        if raw_name.ends_with('/') || raw_name.ends_with('\\') {
            continue;
        }
        let clean_name = normalize_entry_path(&raw_name);
        if clean_name.is_empty() {
            continue;
        }
        // AE-2 AES encryption zeroes CRC32 in the central directory.
        if method == 99 && crc32 == 0 && uncompressed_size > 0 {
            continue;
        }

        let full_entry_path = format!("{prefix}{clean_name}");
        out.push(ParsedArchiveEntry {
            entry_path: full_entry_path.clone(),
            uncompressed_size,
            crc32,
            block_offset: local_header_offset,
            depth,
        });

        if depth < max_nested_depth && detect_archive_format(&clean_name).is_some() {
            nested_candidates.push(ZipCdEntry {
                entry_path: full_entry_path,
                compression_method: method,
                crc32,
                compressed_size,
                uncompressed_size,
                local_header_offset,
            });
        }
    }

    drop(cd_reader);

    for nested in nested_candidates {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".to_string());
        }
        let Some(nested_fmt) = detect_archive_format(&nested.entry_path) else {
            continue;
        };
        if !nested_fmt.is_tar_family() && nested_fmt != ArchiveFormat::Zip {
            continue;
        }
        if nested.uncompressed_size > budget.limit || nested.compressed_size > budget.limit {
            warnings.push(format!(
                "skipped nested archive {} exceeding max_archive_ram_mb",
                nested.entry_path
            ));
            continue;
        }
        let Some(lfh_end) = nested.local_header_offset.checked_add(30) else {
            warnings.push(format!(
                "nested archive {} local header offset overflow",
                nested.entry_path
            ));
            continue;
        };
        if lfh_end > file_len {
            warnings.push(format!(
                "nested archive {} local header out of bounds",
                nested.entry_path
            ));
            continue;
        }
        reader
            .seek(SeekFrom::Start(nested.local_header_offset))
            .map_err(|e| format!("zip LFH seek failed: {e}"))?;
        let mut lfh = [0u8; 30];
        reader
            .read_exact(&mut lfh)
            .map_err(|e| format!("zip LFH read failed: {e}"))?;
        if lfh[0..4] != [0x50, 0x4b, 0x03, 0x04] {
            warnings.push(format!(
                "invalid local header signature for nested {}",
                nested.entry_path
            ));
            continue;
        }
        let lfh_name_len = u16::from_le_bytes([lfh[26], lfh[27]]) as u64;
        let lfh_extra_len = u16::from_le_bytes([lfh[28], lfh[29]]) as u64;
        let Some(data_off) = nested
            .local_header_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(lfh_name_len))
            .and_then(|v| v.checked_add(lfh_extra_len))
        else {
            warnings.push(format!(
                "nested archive {} data offset overflow",
                nested.entry_path
            ));
            continue;
        };
        let Some(data_end) = data_off.checked_add(nested.compressed_size) else {
            warnings.push(format!(
                "nested archive {} payload offset overflow",
                nested.entry_path
            ));
            continue;
        };
        if data_end > file_len {
            warnings.push(format!(
                "nested archive {} payload out of bounds",
                nested.entry_path
            ));
            continue;
        }
        reader
            .seek(SeekFrom::Start(data_off))
            .map_err(|e| format!("zip nested data seek failed: {e}"))?;

        let (payload, _reservation) = match nested.compression_method {
            0 => {
                let Some(res) = budget.try_reserve(nested.compressed_size) else {
                    warnings.push(format!(
                        "skipped nested archive {} exceeding max_archive_ram_mb",
                        nested.entry_path
                    ));
                    continue;
                };
                let cap = usize::try_from(nested.compressed_size)
                    .map_err(|_| "zip nested entry size overflows usize".to_string())?;
                let mut buf = Vec::with_capacity(cap.min(1024 * 1024));
                reader
                    .take(nested.compressed_size)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("zip nested stored read failed: {e}"))?;
                (buf, res)
            }
            8 => {
                let limited_in = reader.take(nested.compressed_size);
                let mut decoder = flate2::read::DeflateDecoder::new(limited_in);
                let mut buf = Vec::new();
                match read_bounded_to_vec(&mut decoder, budget, &mut buf) {
                    Ok((data, res)) => (data, res),
                    Err(e) => {
                        warnings.push(format!("nested zip {}: {e}", nested.entry_path));
                        continue;
                    }
                }
            }
            other => {
                warnings.push(format!(
                    "skipped nested archive {} (unsupported zip method {other})",
                    nested.entry_path
                ));
                continue;
            }
        };

        if crc32fast::hash(&payload) != nested.crc32 {
            warnings.push(format!(
                "CRC32 mismatch reading nested archive {}",
                nested.entry_path
            ));
            continue;
        }

        let sub_prefix = format!("{}::", nested.entry_path);
        let mut cursor = Cursor::new(payload.as_slice());
        if nested_fmt == ArchiveFormat::Zip {
            if let Err(e) = parse_zip_reader(
                &mut cursor,
                &sub_prefix,
                depth + 1,
                max_nested_depth,
                budget,
                cancel,
                out,
                warnings,
            ) {
                warnings.push(format!("nested zip {}: {e}", nested.entry_path));
            }
        } else if nested_fmt.is_tar_family() {
            let mut scratch = vec![0u8; READ_BUFFER_BYTES];
            if let Err(e) = index_tar_file(
                &mut cursor,
                nested_fmt,
                &sub_prefix,
                depth + 1,
                max_nested_depth,
                budget,
                cancel,
                &mut scratch,
                out,
                warnings,
            ) {
                warnings.push(format!("nested tar {}: {e}", nested.entry_path));
            }
        }
    }

    Ok(())
}

fn parse_zip64_extra(
    extra: &[u8],
    need_uncomp: bool,
    need_comp: bool,
    need_offset: bool,
    uncomp_out: &mut u64,
    comp_out: &mut u64,
    offset_out: &mut u64,
) {
    let mut i = 0;
    while i + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[i], extra[i + 1]]);
        let len = u16::from_le_bytes([extra[i + 2], extra[i + 3]]) as usize;
        i += 4;
        if i + len > extra.len() {
            break;
        }
        if tag == 0x0001 {
            let field = &extra[i..i + len];
            let mut pos = 0;
            if need_uncomp && pos + 8 <= field.len() {
                *uncomp_out = u64::from_le_bytes(field[pos..pos + 8].try_into().unwrap());
                pos += 8;
            }
            if need_comp && pos + 8 <= field.len() {
                *comp_out = u64::from_le_bytes(field[pos..pos + 8].try_into().unwrap());
                pos += 8;
            }
            if need_offset && pos + 8 <= field.len() {
                *offset_out = u64::from_le_bytes(field[pos..pos + 8].try_into().unwrap());
            }
            break;
        }
        i += len;
    }
}

fn read_bounded_to_vec<R: Read>(
    reader: &mut R,
    budget: &RamBudget,
    out: &mut Vec<u8>,
) -> Result<(Vec<u8>, RamReservation), String> {
    let mut chunk = [0u8; 8192];
    let mut reservation = budget.empty_reservation();
    loop {
        let n = reader
            .read(&mut chunk)
            .map_err(|e| format!("stream read failed: {e}"))?;
        if n == 0 {
            break;
        }
        if !reservation.try_grow(n as u64, budget.limit) {
            return Err("exceeded max_archive_ram_mb limit".to_string());
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok((std::mem::take(out), reservation))
}

// ---------------------------------------------------------------------------
// Clean-room 7z Signature + kHeader / kEncodedHeader Parser
// ---------------------------------------------------------------------------

const SEVENZ_SIG: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

fn parse_7z_reader<R: Read + Seek>(
    reader: &mut R,
    budget: &RamBudget,
    cancel: &AtomicBool,
    out: &mut Vec<ParsedArchiveEntry>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let file_len = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("7z seek end failed: {e}"))?;
    if file_len < 32 {
        return Err("7z file smaller than 32-byte signature header".to_string());
    }

    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("7z seek start failed: {e}"))?;
    let mut sig = [0u8; 32];
    reader
        .read_exact(&mut sig)
        .map_err(|e| format!("7z header read failed: {e}"))?;
    if sig[0..6] != SEVENZ_SIG {
        return Err("invalid 7z signature".to_string());
    }
    let start_crc = u32::from_le_bytes(sig[8..12].try_into().unwrap());
    if crc32fast::hash(&sig[12..32]) != start_crc {
        return Err("7z StartHeaderCRC mismatch".to_string());
    }

    let next_rel_off = u64::from_le_bytes(sig[12..20].try_into().unwrap());
    let next_size = u64::from_le_bytes(sig[20..28].try_into().unwrap());
    let next_crc = u32::from_le_bytes(sig[28..32].try_into().unwrap());

    if next_size == 0 {
        return Ok(());
    }
    let Some(next_res) = budget.try_reserve(next_size) else {
        return Err("7z next header exceeds max_archive_ram_mb".to_string());
    };
    let next_abs_off = 32u64
        .checked_add(next_rel_off)
        .ok_or_else(|| "7z header offset overflow".to_string())?;
    let next_end = next_abs_off
        .checked_add(next_size)
        .ok_or_else(|| "7z header end overflow".to_string())?;
    if next_end > file_len {
        return Err("7z next header extends past EOF".to_string());
    }

    let next_len = usize::try_from(next_size)
        .map_err(|_| "7z next header size overflows usize".to_string())?;
    reader
        .seek(SeekFrom::Start(next_abs_off))
        .map_err(|e| format!("7z next header seek failed: {e}"))?;
    let mut next_buf = vec![0u8; next_len];
    reader
        .read_exact(&mut next_buf)
        .map_err(|e| format!("7z next header read failed: {e}"))?;
    if crc32fast::hash(&next_buf) != next_crc {
        return Err("7z NextHeaderCRC mismatch".to_string());
    }

    let mut cur = ByteCursor::new(&next_buf);
    let prop_id = cur.read_u8()?;
    let decoded_storage: Vec<u8>;
    let _decoded_res: Option<RamReservation>;
    let header_slice: &[u8] = match prop_id {
        0x01 => cur.rest(),
        0x17 => {
            let (decoded, res) =
                decode_7z_encoded_header(reader, file_len, cur.rest(), budget, cancel, warnings)?;
            decoded_storage = decoded;
            _decoded_res = Some(res);
            if decoded_storage.first().copied() != Some(0x01) {
                return Err("7z decoded header missing kHeader marker".to_string());
            }
            &decoded_storage[1..]
        }
        other => return Err(format!("unexpected 7z root property 0x{other:02x}")),
    };
    let _next_res = next_res;

    parse_7z_kheader(header_slice, out)
}

#[derive(Debug, Clone)]
struct SevenZCoder {
    codec_id: Vec<u8>,
    props: Vec<u8>,
}

#[derive(Debug, Clone)]
struct SevenZFolder {
    total_out_streams: u64,
    coders: Vec<SevenZCoder>,
}

#[derive(Debug, Default)]
struct SevenZStreamsInfo {
    pack_pos: u64,
    pack_sizes: Vec<u64>,
    folders: Vec<SevenZFolder>,
    folder_unpack_sizes: Vec<u64>,
    folder_crcs: Vec<Option<u32>>,
    substream_sizes: Vec<u64>,
    substream_crcs: Vec<Option<u32>>,
}

fn decode_7z_encoded_header<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    streams_bytes: &[u8],
    budget: &RamBudget,
    cancel: &AtomicBool,
    _warnings: &mut Vec<String>,
) -> Result<(Vec<u8>, RamReservation), String> {
    if cancel.load(Ordering::Acquire) {
        return Err("cancelled".to_string());
    }
    let mut cur = ByteCursor::new(streams_bytes);
    let info = parse_7z_streams_info(&mut cur)?;
    if info.folders.len() != 1 || info.pack_sizes.is_empty() {
        return Err("unsupported multi-folder 7z encoded header".to_string());
    }
    let folder = &info.folders[0];
    if folder.coders.len() != 1 {
        return Err("unsupported multi-coder 7z encoded header".to_string());
    }
    let coder = &folder.coders[0];
    let pack_size = info.pack_sizes[0];
    let unpack_size = *info
        .folder_unpack_sizes
        .first()
        .ok_or_else(|| "7z encoded header missing unpack size".to_string())?;
    let Some(_pack_res) = budget.try_reserve(pack_size) else {
        return Err("7z encoded header exceeds max_archive_ram_mb".to_string());
    };
    let Some(unpack_res) = budget.try_reserve(unpack_size) else {
        return Err("7z encoded header exceeds max_archive_ram_mb".to_string());
    };
    let abs_pos = 32u64
        .checked_add(info.pack_pos)
        .ok_or_else(|| "7z encoded header pack_pos overflow".to_string())?;
    let abs_end = abs_pos
        .checked_add(pack_size)
        .ok_or_else(|| "7z encoded header end overflow".to_string())?;
    if abs_end > file_len {
        return Err("7z encoded header extends past EOF".to_string());
    }
    let pack_len = usize::try_from(pack_size)
        .map_err(|_| "7z encoded header pack_size overflows usize".to_string())?;
    let unpack_len = usize::try_from(unpack_size)
        .map_err(|_| "7z encoded header unpack_size overflows usize".to_string())?;
    reader
        .seek(SeekFrom::Start(abs_pos))
        .map_err(|e| format!("7z encoded header seek failed: {e}"))?;
    let mut packed = vec![0u8; pack_len];
    reader
        .read_exact(&mut packed)
        .map_err(|e| format!("7z encoded header read failed: {e}"))?;

    let decompressed = match coder.codec_id.as_slice() {
        [0x00] => packed,
        [0x03, 0x01, 0x01] => {
            if coder.props.len() < 5 {
                return Err("7z LZMA encoded header missing 5-byte properties".to_string());
            }
            let props = coder.props[0];
            let dict_size = u32::from_le_bytes(coder.props[1..5].try_into().unwrap());
            let Some(_dict_res) = budget.try_reserve(u64::from(dict_size)) else {
                return Err("7z LZMA header dictionary exceeds max_archive_ram_mb".to_string());
            };
            let lzma_reader = lzma_rust2::LzmaReader::new_with_props(
                Cursor::new(packed.as_slice()),
                unpack_size,
                props,
                dict_size,
                None,
            )
            .map_err(|e| format!("7z LZMA header decoder init failed: {e}"))?;
            read_bounded_7z_header(lzma_reader, unpack_size, unpack_len, "LZMA")?
        }
        [0x21] => {
            if coder.props.len() != 1 {
                return Err("7z LZMA2 encoded header missing 1-byte properties".to_string());
            }
            let prop = coder.props[0];
            if prop > 40 {
                return Err("7z LZMA2 encoded header invalid dictionary size property".to_string());
            }
            let dict_size: u32 = if prop == 40 {
                u32::MAX
            } else {
                let base = 2 | u32::from(prop & 1);
                base << (prop / 2 + 11)
            };
            let Some(_dict_res) = budget.try_reserve(u64::from(dict_size)) else {
                return Err("7z LZMA2 header dictionary exceeds max_archive_ram_mb".to_string());
            };
            let lzma2_reader =
                lzma_rust2::Lzma2Reader::new(Cursor::new(packed.as_slice()), dict_size, None);
            read_bounded_7z_header(lzma2_reader, unpack_size, unpack_len, "LZMA2")?
        }
        [0x06, 0xF1, 0x07, 0x01] => {
            return Err("encrypted 7z headers are not supported".to_string());
        }
        other => {
            return Err(format!("unsupported 7z header codec {:02x?}", other));
        }
    };

    if let Some(Some(expected_crc)) = info.folder_crcs.first()
        && crc32fast::hash(&decompressed) != *expected_crc
    {
        return Err("7z decoded header CRC mismatch".to_string());
    }
    Ok((decompressed, unpack_res))
}

fn read_bounded_7z_header<R: Read>(
    reader: R,
    unpack_size: u64,
    unpack_len: usize,
    codec: &str,
) -> Result<Vec<u8>, String> {
    let mut decompressed = Vec::with_capacity(unpack_len.min(64 * 1024));
    reader
        .take(unpack_size.saturating_add(1))
        .read_to_end(&mut decompressed)
        .map_err(|e| format!("7z {codec} header decode failed: {e}"))?;
    if decompressed.len() != unpack_len {
        return Err(format!(
            "7z {codec} header unpacked size mismatch ({} != {})",
            decompressed.len(),
            unpack_len
        ));
    }
    Ok(decompressed)
}

fn parse_7z_kheader(bytes: &[u8], out: &mut Vec<ParsedArchiveEntry>) -> Result<(), String> {
    let mut cur = ByteCursor::new(bytes);
    let mut streams_info: Option<SevenZStreamsInfo> = None;
    let mut file_names: Vec<String> = Vec::new();
    let mut empty_stream_flags: Vec<bool> = Vec::new();
    let mut anti_flags: Vec<bool> = Vec::new();

    loop {
        if cur.is_eof() {
            break;
        }
        let prop = cur.read_u8()?;
        match prop {
            0x00 => break, // kEnd
            0x02 => {
                // kArchiveProperties
                loop {
                    let p = cur.read_u8()?;
                    if p == 0x00 {
                        break;
                    }
                    let sz = cur.read_7z_usize("archive property size")?;
                    cur.skip(sz)?;
                }
            }
            0x03 => {
                // kAdditionalStreamsInfo
                let _ = parse_7z_streams_info(&mut cur)?;
            }
            0x04 => {
                // kMainStreamsInfo
                streams_info = Some(parse_7z_streams_info(&mut cur)?);
            }
            0x05 => {
                // kFilesInfo
                let num_files = cur.read_7z_usize("num_files")?;
                if num_files > MAX_7Z_HEADER_COUNT {
                    return Err(format!(
                        "7z num_files exceeds limit ({num_files} > {MAX_7Z_HEADER_COUNT})"
                    ));
                }
                if num_files > cur.remaining().saturating_mul(8) {
                    return Err(format!(
                        "7z num_files ({num_files}) exceeds remaining header bytes ({})",
                        cur.remaining()
                    ));
                }
                let mut empty_count = 0usize;
                let mut anti_empty_bits: Vec<bool> = Vec::new();

                loop {
                    let fprop = cur.read_u8()?;
                    if fprop == 0x00 {
                        break;
                    }
                    let prop_size = cur.read_7z_usize("file property size")?;
                    let prop_data = cur.take_slice(prop_size)?;
                    let mut sub = ByteCursor::new(prop_data);
                    match fprop {
                        0x0E => {
                            // kEmptyStream
                            empty_stream_flags = sub.read_bitfield(num_files)?;
                            empty_count = empty_stream_flags.iter().filter(|&&b| b).count();
                        }
                        0x0F => {
                            // kEmptyFile (distinguishes 0-byte file from dir; no payload needed here)
                        }
                        0x10 => {
                            // kAnti
                            anti_empty_bits = sub.read_bitfield(empty_count)?;
                        }
                        0x11 => {
                            // kName
                            let external = sub.read_u8()?;
                            if external != 0 {
                                return Err("external 7z file names unsupported".to_string());
                            }
                            let name_bytes = sub.rest();
                            if num_files > name_bytes.len() / 2 {
                                return Err(format!(
                                    "7z kName payload ({} bytes) too small for {num_files} files",
                                    name_bytes.len()
                                ));
                            }
                            file_names = vec![String::new(); num_files];
                            let mut pos = 0usize;
                            for slot in &mut file_names {
                                let mut units = Vec::new();
                                while pos + 1 < name_bytes.len() {
                                    let ch =
                                        u16::from_le_bytes([name_bytes[pos], name_bytes[pos + 1]]);
                                    pos += 2;
                                    if ch == 0 {
                                        break;
                                    }
                                    units.push(ch);
                                }
                                *slot = normalize_entry_path(&String::from_utf16_lossy(&units));
                            }
                        }
                        _ => {}
                    }
                }

                if empty_stream_flags.is_empty() && !anti_empty_bits.is_empty() {
                    return Err("7z kAnti present without kEmptyStream".to_string());
                }
                if !anti_empty_bits.is_empty() {
                    anti_flags = vec![false; num_files];
                    let mut empty_idx = 0usize;
                    for i in 0..empty_stream_flags.len().min(num_files) {
                        if empty_stream_flags[i] {
                            if empty_idx < anti_empty_bits.len() && anti_empty_bits[empty_idx] {
                                anti_flags[i] = true;
                            }
                            empty_idx += 1;
                        }
                    }
                }
            }
            other => return Err(format!("unexpected 7z header property 0x{other:02x}")),
        }
    }

    let Some(streams) = streams_info else {
        return Ok(());
    };

    let mut stream_idx = 0usize;
    for (i, name) in file_names.into_iter().enumerate() {
        let is_empty = empty_stream_flags.get(i).copied().unwrap_or(false);
        let is_anti = anti_flags.get(i).copied().unwrap_or(false);
        if is_empty || is_anti {
            continue;
        }
        let Some(&size) = streams.substream_sizes.get(stream_idx) else {
            break;
        };
        let crc_opt = streams.substream_crcs.get(stream_idx).copied().flatten();
        stream_idx += 1;
        if let Some(crc32) = crc_opt
            && !name.is_empty()
        {
            out.push(ParsedArchiveEntry {
                entry_path: name,
                uncompressed_size: size,
                crc32,
                block_offset: 0,
                depth: 0,
            });
        }
    }

    Ok(())
}

fn parse_7z_streams_info(cur: &mut ByteCursor<'_>) -> Result<SevenZStreamsInfo, String> {
    let mut info = SevenZStreamsInfo::default();
    let mut saw_substreams = false;

    loop {
        let prop = cur.read_u8()?;
        match prop {
            0x00 => break, // kEnd
            0x06 => {
                // kPackInfo
                info.pack_pos = cur.read_7z_number()?;
                let num_pack = cur.read_7z_usize("num_pack")?;
                if num_pack > MAX_7Z_HEADER_COUNT || num_pack > cur.remaining().saturating_mul(8) {
                    return Err(format!("7z num_pack out of bounds: {num_pack}"));
                }
                loop {
                    let p = cur.read_u8()?;
                    match p {
                        0x00 => break,
                        0x09 => {
                            if num_pack > cur.remaining() {
                                return Err(format!(
                                    "7z num_pack ({num_pack}) exceeds remaining header bytes ({})",
                                    cur.remaining()
                                ));
                            }
                            info.pack_sizes.clear();
                            info.pack_sizes.reserve(num_pack);
                            for _ in 0..num_pack {
                                info.pack_sizes.push(cur.read_7z_number()?);
                            }
                        }
                        0x0A => {
                            let _ = read_7z_digests(cur, num_pack)?;
                        }
                        other => return Err(format!("unexpected 7z PackInfo prop 0x{other:02x}")),
                    }
                }
            }
            0x07 => {
                // kUnpackInfo
                let folder_prop = cur.read_u8()?;
                if folder_prop != 0x0B {
                    return Err(format!(
                        "expected 7z kFolder (0x0B), got 0x{folder_prop:02x}"
                    ));
                }
                let num_folders = cur.read_7z_count(MAX_7Z_HEADER_COUNT, 1, "num_folders")?;
                let external = cur.read_u8()?;
                if external != 0 {
                    return Err("external 7z UnpackInfo unsupported".to_string());
                }
                info.folders.reserve(num_folders);
                for _ in 0..num_folders {
                    let num_coders = cur.read_7z_count(MAX_7Z_HEADER_COUNT, 1, "num_coders")?;
                    let mut total_in = 0u64;
                    let mut total_out = 0u64;
                    let mut coders = Vec::with_capacity(num_coders);
                    for _ in 0..num_coders {
                        let flags = cur.read_u8()?;
                        let id_size = (flags & 0x0F) as usize;
                        let is_complex = (flags & 0x10) != 0;
                        let has_attrs = (flags & 0x20) != 0;
                        let codec_id = cur.take_slice(id_size)?.to_vec();
                        let (in_s, out_s) = if is_complex {
                            (cur.read_7z_number()?, cur.read_7z_number()?)
                        } else {
                            (1, 1)
                        };
                        total_in = total_in
                            .checked_add(in_s)
                            .ok_or_else(|| "7z coder total_in overflow".to_string())?;
                        total_out = total_out
                            .checked_add(out_s)
                            .ok_or_else(|| "7z coder total_out overflow".to_string())?;
                        let props = if has_attrs {
                            let psize = cur.read_7z_usize("coder props size")?;
                            cur.take_slice(psize)?.to_vec()
                        } else {
                            Vec::new()
                        };
                        coders.push(SevenZCoder { codec_id, props });
                    }
                    let num_bind_pairs = total_out.saturating_sub(1);
                    if num_bind_pairs > (cur.remaining() / 2) as u64 {
                        return Err("7z num_bind_pairs exceeds remaining header bytes".to_string());
                    }
                    for _ in 0..num_bind_pairs {
                        let _in_idx = cur.read_7z_number()?;
                        let _out_idx = cur.read_7z_number()?;
                    }
                    let num_packed_streams = total_in.saturating_sub(num_bind_pairs);
                    if num_packed_streams > 1 {
                        if num_packed_streams > cur.remaining() as u64 {
                            return Err(
                                "7z num_packed_streams exceeds remaining header bytes".to_string()
                            );
                        }
                        for _ in 0..num_packed_streams {
                            let _ = cur.read_7z_number()?;
                        }
                    }
                    info.folders.push(SevenZFolder {
                        total_out_streams: total_out,
                        coders,
                    });
                }

                let unpack_sz_prop = cur.read_u8()?;
                if unpack_sz_prop != 0x0C {
                    return Err(format!(
                        "expected 7z kCodersUnpackSize (0x0C), got 0x{unpack_sz_prop:02x}"
                    ));
                }
                for folder in &info.folders {
                    if folder.total_out_streams > cur.remaining() as u64 {
                        return Err("7z folder total_out_streams exceeds remaining header bytes"
                            .to_string());
                    }
                    let mut last_sz = 0u64;
                    for _ in 0..folder.total_out_streams {
                        last_sz = cur.read_7z_number()?;
                    }
                    info.folder_unpack_sizes.push(last_sz);
                }

                info.folder_crcs = vec![None; info.folders.len()];
                loop {
                    let p = cur.read_u8()?;
                    match p {
                        0x00 => break,
                        0x0A => {
                            info.folder_crcs = read_7z_digests(cur, info.folders.len())?;
                        }
                        other => {
                            return Err(format!("unexpected 7z UnpackInfo prop 0x{other:02x}"));
                        }
                    }
                }
            }
            0x08 => {
                // kSubStreamsInfo
                saw_substreams = true;
                let num_folders = info.folders.len();
                let mut num_streams = vec![1usize; num_folders];
                let mut explicit_sizes: Option<Vec<u64>> = None;
                let mut explicit_crcs: Option<Vec<Option<u32>>> = None;

                loop {
                    let p = cur.read_u8()?;
                    match p {
                        0x00 => break,
                        0x0D => {
                            let mut total_streams = 0usize;
                            for slot in &mut num_streams {
                                let s = cur.read_7z_usize("num_streams")?;
                                if s > MAX_7Z_HEADER_COUNT {
                                    return Err(format!(
                                        "7z num_streams exceeds limit ({s} > {MAX_7Z_HEADER_COUNT})"
                                    ));
                                }
                                total_streams = total_streams
                                    .checked_add(s)
                                    .ok_or_else(|| "7z total_streams overflow".to_string())?;
                                if total_streams > MAX_7Z_HEADER_COUNT {
                                    return Err(
                                        "7z cumulative num_streams exceeds limit".to_string()
                                    );
                                }
                                *slot = s;
                            }
                        }
                        0x09 => {
                            let mut sizes = Vec::new();
                            for (f_idx, &count) in num_streams.iter().enumerate() {
                                if count == 0 {
                                    continue;
                                }
                                if count - 1 > cur.remaining() {
                                    return Err("7z substream sizes exceed remaining header bytes"
                                        .to_string());
                                }
                                let folder_total =
                                    info.folder_unpack_sizes.get(f_idx).copied().unwrap_or(0);
                                let mut sum = 0u64;
                                for _ in 0..count - 1 {
                                    let s = cur.read_7z_number()?;
                                    sum = sum.saturating_add(s);
                                    sizes.push(s);
                                }
                                sizes.push(folder_total.saturating_sub(sum));
                            }
                            explicit_sizes = Some(sizes);
                        }
                        0x0A => {
                            let mut num_digests = 0usize;
                            for (f_idx, &count) in num_streams.iter().enumerate() {
                                let has_folder_crc =
                                    info.folder_crcs.get(f_idx).copied().flatten().is_some();
                                if count != 1 || !has_folder_crc {
                                    num_digests = num_digests
                                        .checked_add(count)
                                        .ok_or_else(|| "7z num_digests overflow".to_string())?;
                                    if num_digests > MAX_7Z_HEADER_COUNT {
                                        return Err("7z num_digests exceeds limit".to_string());
                                    }
                                }
                            }
                            let digests = read_7z_digests(cur, num_digests)?;
                            let mut d_idx = 0usize;
                            let mut merged = Vec::new();
                            for (f_idx, &count) in num_streams.iter().enumerate() {
                                let folder_crc = info.folder_crcs.get(f_idx).copied().flatten();
                                if count == 1 && folder_crc.is_some() {
                                    merged.push(folder_crc);
                                } else {
                                    for _ in 0..count {
                                        merged.push(digests.get(d_idx).copied().flatten());
                                        d_idx += 1;
                                    }
                                }
                            }
                            explicit_crcs = Some(merged);
                        }
                        other => {
                            return Err(format!("unexpected 7z SubStreamsInfo prop 0x{other:02x}"));
                        }
                    }
                }

                info.substream_sizes = match explicit_sizes {
                    Some(s) => s,
                    None => info.folder_unpack_sizes.clone(),
                };
                info.substream_crcs = match explicit_crcs {
                    Some(c) => c,
                    None => {
                        let mut fallback = Vec::new();
                        for (f_idx, &count) in num_streams.iter().enumerate() {
                            if count == 1 {
                                fallback.push(info.folder_crcs.get(f_idx).copied().flatten());
                            } else {
                                fallback.extend(std::iter::repeat_n(None, count));
                            }
                        }
                        fallback
                    }
                };
            }
            other => return Err(format!("unexpected 7z StreamsInfo prop 0x{other:02x}")),
        }
    }

    if !saw_substreams {
        info.substream_sizes = info.folder_unpack_sizes.clone();
        info.substream_crcs = info.folder_crcs.clone();
    }

    Ok(info)
}

fn read_7z_digests(cur: &mut ByteCursor<'_>, count: usize) -> Result<Vec<Option<u32>>, String> {
    if count > MAX_7Z_HEADER_COUNT {
        return Err(format!(
            "7z digest count exceeds limit ({count} > {MAX_7Z_HEADER_COUNT})"
        ));
    }
    if count == 0 {
        let _all_defined = cur.read_u8()?;
        return Ok(Vec::new());
    }
    let all_defined = cur.read_u8()?;
    let defined = if all_defined == 0 {
        cur.read_bitfield(count)?
    } else {
        if count > cur.remaining() / 4 {
            return Err(format!(
                "7z digest count ({count}) exceeds remaining header bytes ({})",
                cur.remaining()
            ));
        }
        vec![true; count]
    };
    let defined_count = defined.iter().filter(|&&b| b).count();
    if defined_count > cur.remaining() / 4 {
        return Err(format!(
            "7z defined digests ({defined_count}) exceed remaining header bytes ({})",
            cur.remaining()
        ));
    }
    let mut out = Vec::with_capacity(count);
    for is_def in defined {
        if is_def {
            out.push(Some(cur.read_u32_le()?));
        } else {
            out.push(None);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Clean-room RAR4 & RAR5 Header X-Ray Parser
// ---------------------------------------------------------------------------

const RAR4_SIG: [u8; 7] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x00];
const RAR5_SIG: [u8; 8] = [0x52, 0x61, 0x72, 0x21, 0x1A, 0x07, 0x01, 0x00];

fn parse_rar_reader<R: Read + Seek>(
    reader: &mut R,
    budget: &RamBudget,
    cancel: &AtomicBool,
    out: &mut Vec<ParsedArchiveEntry>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let file_len = reader
        .seek(SeekFrom::End(0))
        .map_err(|e| format!("rar seek end failed: {e}"))?;
    if file_len < 7 {
        return Err("rar file shorter than signature".to_string());
    }
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("rar seek start failed: {e}"))?;
    let mut sig = [0u8; 8];
    let head_len = file_len.min(8) as usize;
    reader
        .read_exact(&mut sig[..head_len])
        .map_err(|e| format!("rar signature read failed: {e}"))?;

    if head_len == 8 && sig == RAR5_SIG {
        parse_rar5_blocks(reader, file_len, budget, cancel, out, warnings)
    } else if sig[..7] == RAR4_SIG {
        parse_rar4_blocks(reader, file_len, budget, cancel, out, warnings)
    } else {
        Err("invalid RAR signature".to_string())
    }
}

fn parse_rar4_blocks<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    budget: &RamBudget,
    cancel: &AtomicBool,
    out: &mut Vec<ParsedArchiveEntry>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let mut pos = 7u64;
    while pos + 7 <= file_len {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".to_string());
        }
        reader
            .seek(SeekFrom::Start(pos))
            .map_err(|e| format!("rar4 seek failed: {e}"))?;
        let mut base = [0u8; 7];
        reader
            .read_exact(&mut base)
            .map_err(|e| format!("rar4 block read failed: {e}"))?;
        let head_type = base[2];
        let head_flags = u16::from_le_bytes([base[3], base[4]]);
        let head_size = u16::from_le_bytes([base[5], base[6]]) as u64;
        if head_size < 7 || pos + head_size > file_len {
            return Err("rar4 invalid block size".to_string());
        }
        if head_type == 0x7B {
            break; // ENDARC
        }
        if head_type == 0x73 && (head_flags & 0x0080) != 0 {
            warnings.push("encrypted RAR4 headers are not supported".to_string());
            break;
        }
        if head_type == 0x74 {
            let rem_len = (head_size - 7) as usize;
            if rem_len < 25 {
                return Err("rar4 file header truncated".to_string());
            }
            let Some(_hdr_res) = budget.try_reserve(rem_len as u64) else {
                return Err("rar4 file header exceeds max_archive_ram_mb".to_string());
            };
            let mut body = vec![0u8; rem_len];
            reader
                .read_exact(&mut body)
                .map_err(|e| format!("rar4 file header read failed: {e}"))?;

            let pack_low = u32::from_le_bytes(body[0..4].try_into().unwrap()) as u64;
            let unp_low = u32::from_le_bytes(body[4..8].try_into().unwrap()) as u64;
            let file_crc = u32::from_le_bytes(body[9..13].try_into().unwrap());
            let name_size = u16::from_le_bytes(body[19..21].try_into().unwrap()) as usize;

            let is_large = (head_flags & 0x0100) != 0;
            let (pack_size, unp_size, name_off) = if is_large {
                if body.len() < 33 {
                    return Err("rar4 LHD_LARGE header truncated".to_string());
                }
                let high_pack = u32::from_le_bytes(body[25..29].try_into().unwrap()) as u64;
                let high_unp = u32::from_le_bytes(body[29..33].try_into().unwrap()) as u64;
                ((high_pack << 32) | pack_low, (high_unp << 32) | unp_low, 33)
            } else {
                (pack_low, unp_low, 25)
            };

            let is_dir = (head_flags & 0x00E0) == 0x00E0;
            if !is_dir && name_off + name_size <= body.len() {
                let raw_name = &body[name_off..name_off + name_size];
                // RAR4 LHD_UNICODE appends NUL + encoded name after ASCII name.
                let ascii_slice = raw_name
                    .iter()
                    .position(|&b| b == 0)
                    .map(|idx| &raw_name[..idx])
                    .unwrap_or(raw_name);
                let name = normalize_entry_path(&String::from_utf8_lossy(ascii_slice));
                if !name.is_empty() {
                    out.push(ParsedArchiveEntry {
                        entry_path: name,
                        uncompressed_size: unp_size,
                        crc32: file_crc,
                        block_offset: pos,
                        depth: 0,
                    });
                }
            }

            pos = pos
                .checked_add(head_size)
                .and_then(|p| p.checked_add(pack_size))
                .ok_or_else(|| "rar4 offset overflow".to_string())?;
        } else {
            let add_size = if (head_flags & 0x8000) != 0 && head_size >= 11 {
                let mut sz_buf = [0u8; 4];
                reader
                    .read_exact(&mut sz_buf)
                    .map_err(|e| format!("rar4 add_size read failed: {e}"))?;
                u32::from_le_bytes(sz_buf) as u64
            } else {
                0
            };
            pos = pos
                .checked_add(head_size)
                .and_then(|p| p.checked_add(add_size))
                .ok_or_else(|| "rar4 offset overflow".to_string())?;
        }
    }
    Ok(())
}

fn parse_rar5_blocks<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    budget: &RamBudget,
    cancel: &AtomicBool,
    out: &mut Vec<ParsedArchiveEntry>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let mut pos = 8u64;
    while pos + 5 <= file_len {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".to_string());
        }
        reader
            .seek(SeekFrom::Start(pos))
            .map_err(|e| format!("rar5 seek failed: {e}"))?;
        let mut crc_buf = [0u8; 4];
        reader
            .read_exact(&mut crc_buf)
            .map_err(|e| format!("rar5 crc read failed: {e}"))?;
        let (header_size, vint_len) = read_vint_from_reader(reader)?;
        if header_size == 0 {
            return Err("rar5 invalid header size".to_string());
        }
        let Some(_hdr_res) = budget.try_reserve(header_size) else {
            return Err("rar5 header exceeds max_archive_ram_mb".to_string());
        };
        let hdr_len = usize::try_from(header_size)
            .map_err(|_| "rar5 header size overflows usize".to_string())?;
        let body_start = pos
            .checked_add(4 + vint_len as u64)
            .ok_or_else(|| "rar5 offset overflow".to_string())?;
        let body_end = body_start
            .checked_add(header_size)
            .ok_or_else(|| "rar5 header end overflow".to_string())?;
        if body_end > file_len {
            return Err("rar5 header extends past EOF".to_string());
        }

        let mut hdr = vec![0u8; hdr_len];
        reader
            .read_exact(&mut hdr)
            .map_err(|e| format!("rar5 header read failed: {e}"))?;
        let mut cur = ByteCursor::new(&hdr);
        let header_type = cur.read_vint()?;
        let header_flags = cur.read_vint()?;
        if (header_flags & 0x0001) != 0 {
            let _extra_size = cur.read_vint()?;
        }
        let data_size = if (header_flags & 0x0002) != 0 {
            cur.read_vint()?
        } else {
            0
        };

        match header_type {
            4 => {
                warnings.push("encrypted RAR5 headers are not supported".to_string());
                break;
            }
            5 => break, // ENDARC
            2 => {
                // FILE_HEAD
                let file_flags = cur.read_vint()?;
                let unpacked_size = cur.read_vint()?;
                let _attributes = cur.read_vint()?;
                if (file_flags & 0x0002) != 0 {
                    let _mtime = cur.read_u32_le()?;
                }
                let data_crc = if (file_flags & 0x0004) != 0 {
                    Some(cur.read_u32_le()?)
                } else {
                    None
                };
                let _compression_info = cur.read_vint()?;
                let _host_os = cur.read_vint()?;
                let name_len_u64 = cur.read_vint()?;
                let name_len = usize::try_from(name_len_u64)
                    .map_err(|_| "rar5 name_len overflows usize".to_string())?;
                let name_bytes = cur.take_slice(name_len)?;
                let is_dir = (file_flags & 0x0001) != 0;
                let size_unknown = (file_flags & 0x0008) != 0;
                if !is_dir
                    && !size_unknown
                    && let Some(crc32) = data_crc
                {
                    let name = normalize_entry_path(&String::from_utf8_lossy(name_bytes));
                    if !name.is_empty() {
                        out.push(ParsedArchiveEntry {
                            entry_path: name,
                            uncompressed_size: unpacked_size,
                            crc32,
                            block_offset: pos,
                            depth: 0,
                        });
                    }
                }
            }
            _ => {}
        }

        pos = body_start
            .checked_add(header_size)
            .and_then(|p| p.checked_add(data_size))
            .ok_or_else(|| "rar5 offset overflow".to_string())?;
    }
    Ok(())
}

fn read_vint_from_reader<R: Read>(reader: &mut R) -> Result<(u64, usize), String> {
    let mut val = 0u64;
    let mut shift = 0u32;
    let mut count = 0usize;
    loop {
        if count >= 10 {
            return Err("vint overflow".to_string());
        }
        let mut b = [0u8; 1];
        reader
            .read_exact(&mut b)
            .map_err(|e| format!("vint read failed: {e}"))?;
        count += 1;
        val |= u64::from(b[0] & 0x7F) << shift;
        if (b[0] & 0x80) == 0 {
            return Ok((val, count));
        }
        shift += 7;
    }
}

// ---------------------------------------------------------------------------
// Stage B: Bounded Streaming TAR / TAR.GZ / TAR.BZ2 / TAR.XZ / TAR.ZST Indexer
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn index_tar_file<R: Read>(
    reader: R,
    fmt: ArchiveFormat,
    prefix: &str,
    depth: u8,
    max_nested_depth: u8,
    budget: &RamBudget,
    cancel: &AtomicBool,
    buf: &mut [u8],
    out: &mut Vec<ParsedArchiveEntry>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let buf_reader = BufReader::with_capacity(READ_BUFFER_BYTES, reader);
    match fmt {
        ArchiveFormat::Tar => stream_tar_entries(
            buf_reader,
            prefix,
            depth,
            max_nested_depth,
            budget,
            cancel,
            buf,
            out,
            warnings,
        ),
        ArchiveFormat::TarGz => {
            let dec = flate2::read::GzDecoder::new(buf_reader);
            stream_tar_entries(
                dec,
                prefix,
                depth,
                max_nested_depth,
                budget,
                cancel,
                buf,
                out,
                warnings,
            )
        }
        ArchiveFormat::TarBz2 => {
            let dec = bzip2_rs::DecoderReader::new(buf_reader);
            stream_tar_entries(
                dec,
                prefix,
                depth,
                max_nested_depth,
                budget,
                cancel,
                buf,
                out,
                warnings,
            )
        }
        ArchiveFormat::TarZst => {
            let dec = ruzstd::decoding::StreamingDecoder::new(buf_reader)
                .map_err(|e| format!("zstd decoder init failed: {e}"))?;
            stream_tar_entries(
                dec,
                prefix,
                depth,
                max_nested_depth,
                budget,
                cancel,
                buf,
                out,
                warnings,
            )
        }
        ArchiveFormat::TarXz => stream_tar_xz(
            buf_reader,
            prefix,
            depth,
            max_nested_depth,
            budget,
            cancel,
            buf,
            out,
            warnings,
        ),
        _ => Err("not a tar archive format".to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_tar_xz<R: BufRead>(
    reader: R,
    prefix: &str,
    depth: u8,
    max_nested_depth: u8,
    budget: &RamBudget,
    cancel: &AtomicBool,
    buf: &mut [u8],
    out: &mut Vec<ParsedArchiveEntry>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let mem_limit_kb = u32::try_from(budget.remaining() / 1024).unwrap_or(u32::MAX);
    let xz_reader = lzma_rust2::XzReader::new_mem_limit(reader, true, mem_limit_kb);
    stream_tar_entries(
        xz_reader,
        prefix,
        depth,
        max_nested_depth,
        budget,
        cancel,
        buf,
        out,
        warnings,
    )
}

#[allow(clippy::too_many_arguments)]
fn stream_tar_entries<R: Read>(
    reader: R,
    prefix: &str,
    depth: u8,
    max_nested_depth: u8,
    budget: &RamBudget,
    cancel: &AtomicBool,
    buf: &mut [u8],
    out: &mut Vec<ParsedArchiveEntry>,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let mut archive = tar::Archive::new(reader);
    let entries = archive
        .entries()
        .map_err(|e| format!("tar read entries failed: {e}"))?;

    for entry_res in entries {
        if cancel.load(Ordering::Acquire) {
            return Err("cancelled".to_string());
        }
        let mut entry = entry_res.map_err(|e| format!("tar entry header failed: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let entry_size = entry.header().size().unwrap_or(0);
        let block_offset = entry.raw_file_position();
        let raw_path = entry
            .path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let clean_name = normalize_entry_path(&raw_path);
        if clean_name.is_empty() {
            continue;
        }
        let full_entry_path = format!("{prefix}{clean_name}");

        let nested_fmt = if depth < max_nested_depth {
            detect_archive_format(&clean_name)
                .filter(|f| *f == ArchiveFormat::Zip || f.is_tar_family())
        } else {
            None
        };
        let mut capture_nested =
            nested_fmt.is_some() && entry_size > 0 && entry_size <= budget.limit;
        if nested_fmt.is_some() && entry_size > budget.limit {
            warnings.push(format!(
                "skipped nested archive {full_entry_path} exceeding max_archive_ram_mb"
            ));
        }

        let mut nested_buf = if capture_nested {
            Vec::with_capacity(entry_size.min(1024 * 1024) as usize)
        } else {
            Vec::new()
        };
        let mut reservation = if capture_nested {
            Some(budget.empty_reservation())
        } else {
            None
        };
        let mut hasher = crc32fast::Hasher::new();
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err("cancelled".to_string());
            }
            let n = entry
                .read(buf)
                .map_err(|e| format!("tar entry read failed ({full_entry_path}): {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            if capture_nested {
                if let Some(res) = reservation.as_mut()
                    && res.try_grow(n as u64, budget.limit)
                {
                    nested_buf.extend_from_slice(&buf[..n]);
                } else {
                    nested_buf = Vec::new();
                    reservation = None;
                    capture_nested = false;
                    warnings.push(format!(
                        "skipped nested archive {full_entry_path} exceeding max_archive_ram_mb"
                    ));
                }
            }
        }
        let crc32 = hasher.finalize();

        out.push(ParsedArchiveEntry {
            entry_path: full_entry_path.clone(),
            uncompressed_size: entry_size,
            crc32,
            block_offset,
            depth,
        });

        if let Some(nfmt) = nested_fmt
            && !nested_buf.is_empty()
        {
            let sub_prefix = format!("{full_entry_path}::");
            let mut cursor = Cursor::new(nested_buf.as_slice());
            if nfmt == ArchiveFormat::Zip {
                if let Err(e) = parse_zip_reader(
                    &mut cursor,
                    &sub_prefix,
                    depth + 1,
                    max_nested_depth,
                    budget,
                    cancel,
                    out,
                    warnings,
                ) {
                    warnings.push(format!("nested zip {full_entry_path}: {e}"));
                }
            } else if nfmt.is_tar_family() {
                let mut sub_buf = vec![0u8; READ_BUFFER_BYTES];
                if let Err(e) = index_tar_file(
                    &mut cursor,
                    nfmt,
                    &sub_prefix,
                    depth + 1,
                    max_nested_depth,
                    budget,
                    cancel,
                    &mut sub_buf,
                    out,
                    warnings,
                ) {
                    warnings.push(format!("nested tar {full_entry_path}: {e}"));
                }
            }
        }
        drop(nested_buf);
        drop(reservation);
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Bounded ByteCursor Helper
// ---------------------------------------------------------------------------

struct ByteCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    fn read_7z_usize(&mut self, label: &str) -> Result<usize, String> {
        let raw = self.read_7z_number()?;
        usize::try_from(raw).map_err(|_| format!("7z {label} overflows usize: {raw}"))
    }

    fn read_7z_count(
        &mut self,
        max_count: usize,
        min_bytes_per_item: usize,
        label: &str,
    ) -> Result<usize, String> {
        let count = self.read_7z_usize(label)?;
        if count > max_count {
            return Err(format!("7z {label} exceeds limit ({count} > {max_count})"));
        }
        if let Some(max_possible) = self.remaining().checked_div(min_bytes_per_item)
            && count > max_possible
        {
            return Err(format!(
                "7z {label} ({count}) exceeds remaining header bytes ({})",
                self.remaining()
            ));
        }
        Ok(count)
    }

    fn skip(&mut self, n: usize) -> Result<(), String> {
        let _ = self.take_slice(n)?;
        Ok(())
    }

    fn take_slice(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| "cursor overflow".to_string())?;
        if end > self.data.len() {
            return Err("unexpected EOF while parsing archive header".to_string());
        }
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let s = self.take_slice(1)?;
        Ok(s[0])
    }

    fn read_u32_le(&mut self) -> Result<u32, String> {
        let s = self.take_slice(4)?;
        Ok(u32::from_le_bytes(s.try_into().unwrap()))
    }

    fn read_7z_number(&mut self) -> Result<u64, String> {
        let first = self.read_u8()?;
        let mut mask = 0x80u8;
        let mut value = 0u64;
        for i in 0..8 {
            if (first & mask) == 0 {
                let high = u64::from(first & (mask - 1));
                value |= high << (8 * i);
                return Ok(value);
            }
            let b = u64::from(self.read_u8()?);
            value |= b << (8 * i);
            mask >>= 1;
        }
        Ok(value)
    }

    fn read_vint(&mut self) -> Result<u64, String> {
        let mut val = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            let b = self.read_u8()?;
            val |= u64::from(b & 0x7F) << shift;
            if (b & 0x80) == 0 {
                return Ok(val);
            }
            shift += 7;
        }
        Err("rar5 vint overflow".to_string())
    }

    fn read_bitfield(&mut self, count: usize) -> Result<Vec<bool>, String> {
        let byte_len = count.div_ceil(8);
        let bytes = self.take_slice(byte_len)?;
        let mut bits = Vec::with_capacity(count);
        for i in 0..count {
            let b = bytes[i / 8];
            let bit = (b >> (7 - (i % 8))) & 1 != 0;
            bits.push(bit);
        }
        Ok(bits)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::sync::Arc;

    use flate2::Compression;
    use flate2::write::{DeflateEncoder, GzEncoder};

    use super::*;
    use crate::models::ScanOptions;
    use crate::platform::MockPlatform;
    use crate::scanner::Scanner;

    fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i.wrapping_mul(31) % 251) as u8))
            .collect()
    }

    fn scan_dir(root: &Path) -> ScanSnapshot {
        let scanner = Scanner::new(Arc::new(MockPlatform::default()));
        scanner.scan_path(root, ScanOptions::default()).unwrap()
    }

    /// Builds a valid ZIP32 (or ZIP64 when `use_zip64` is true) in memory with stored/deflated entries.
    fn build_zip_bytes(entries: &[(&str, &[u8], bool)], use_zip64: bool) -> Vec<u8> {
        let mut out = Vec::new();
        struct CdMeta {
            name: String,
            method: u16,
            crc: u32,
            comp_size: u64,
            uncomp_size: u64,
            lfh_offset: u64,
        }
        let mut cd_entries = Vec::new();

        for &(name, data, deflate) in entries {
            let crc = crc32fast::hash(data);
            let (method, compressed) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(data).unwrap();
                (8u16, enc.finish().unwrap())
            } else {
                (0u16, data.to_vec())
            };
            let lfh_offset = out.len() as u64;
            let name_bytes = name.as_bytes();

            // Local file header (30 bytes)
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&compressed);

            cd_entries.push(CdMeta {
                name: name.to_string(),
                method,
                crc,
                comp_size: compressed.len() as u64,
                uncomp_size: data.len() as u64,
                lfh_offset,
            });
        }

        let cd_offset = out.len() as u64;
        for cd in &cd_entries {
            let name_bytes = cd.name.as_bytes();
            let mut extra = Vec::new();
            let (u32_comp, u32_uncomp, u32_lfh) = if use_zip64 {
                extra.extend_from_slice(&0x0001u16.to_le_bytes());
                extra.extend_from_slice(&24u16.to_le_bytes());
                extra.extend_from_slice(&cd.uncomp_size.to_le_bytes());
                extra.extend_from_slice(&cd.comp_size.to_le_bytes());
                extra.extend_from_slice(&cd.lfh_offset.to_le_bytes());
                (0xFFFF_FFFFu32, 0xFFFF_FFFFu32, 0xFFFF_FFFFu32)
            } else {
                (
                    cd.comp_size as u32,
                    cd.uncomp_size as u32,
                    cd.lfh_offset as u32,
                )
            };

            out.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&0x0800u16.to_le_bytes());
            out.extend_from_slice(&cd.method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&cd.crc.to_le_bytes());
            out.extend_from_slice(&u32_comp.to_le_bytes());
            out.extend_from_slice(&u32_uncomp.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // comment len
            out.extend_from_slice(&0u16.to_le_bytes()); // disk start
            out.extend_from_slice(&0u16.to_le_bytes()); // int attrs
            out.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
            out.extend_from_slice(&u32_lfh.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&extra);
        }
        let cd_size = (out.len() as u64) - cd_offset;

        if use_zip64 {
            let z64_eocd_off = out.len() as u64;
            out.extend_from_slice(&[0x50, 0x4b, 0x06, 0x06]);
            out.extend_from_slice(&44u64.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(cd_entries.len() as u64).to_le_bytes());
            out.extend_from_slice(&(cd_entries.len() as u64).to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());

            // ZIP64 EOCD Locator (20 bytes)
            out.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&z64_eocd_off.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());
        }

        // EOCD (22 bytes)
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        let entries_16 = if use_zip64 {
            0xFFFFu16
        } else {
            cd_entries.len() as u16
        };
        out.extend_from_slice(&entries_16.to_le_bytes());
        out.extend_from_slice(&entries_16.to_le_bytes());
        let (cd_sz_32, cd_off_32) = if use_zip64 {
            (0xFFFF_FFFFu32, 0xFFFF_FFFFu32)
        } else {
            (cd_size as u32, cd_offset as u32)
        };
        out.extend_from_slice(&cd_sz_32.to_le_bytes());
        out.extend_from_slice(&cd_off_32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn write_rar4_header_only_fixture(entries: &[(&str, u64, u32, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&RAR4_SIG);
        // MAIN_HEAD (13 bytes)
        out.extend_from_slice(&0u16.to_le_bytes());
        out.push(0x73);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&13u16.to_le_bytes());
        out.extend_from_slice(&[0u8; 6]);

        for &(name, unp_size, crc, pack_size) in entries {
            let name_bytes = name.as_bytes();
            let head_size = (7 + 25 + name_bytes.len()) as u16;
            out.extend_from_slice(&0u16.to_le_bytes()); // head_crc
            out.push(0x74); // FILE_HEAD
            out.extend_from_slice(&0x8000u16.to_le_bytes()); // LONG_BLOCK
            out.extend_from_slice(&head_size.to_le_bytes());
            out.extend_from_slice(&pack_size.to_le_bytes());
            out.extend_from_slice(&(unp_size as u32).to_le_bytes());
            out.push(3); // Unix
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // ftime
            out.push(29); // unp_ver
            out.push(0x33); // compressed method (not stored; parser must seek without decompressing)
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // attr
            out.extend_from_slice(name_bytes);
            out.resize(out.len() + pack_size as usize, 0xAA); // opaque packed payload
        }

        // ENDARC
        out.extend_from_slice(&0u16.to_le_bytes());
        out.push(0x7B);
        out.extend_from_slice(&0x4000u16.to_le_bytes());
        out.extend_from_slice(&7u16.to_le_bytes());
        out
    }

    fn push_vint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut byte = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    fn write_rar5_header_only_fixture(entries: &[(&str, u64, u32, u64)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&RAR5_SIG);

        // Main archive header (type=1, flags=0)
        let mut main_body = Vec::new();
        push_vint(&mut main_body, 1);
        push_vint(&mut main_body, 0);
        push_vint(&mut main_body, 0); // archive flags
        out.extend_from_slice(&0u32.to_le_bytes());
        push_vint(&mut out, main_body.len() as u64);
        out.extend_from_slice(&main_body);

        for &(name, unp_size, crc, data_size) in entries {
            let mut body = Vec::new();
            push_vint(&mut body, 2); // FILE_HEAD
            push_vint(&mut body, 0x0002); // DATA_AREA present
            push_vint(&mut body, data_size);
            push_vint(&mut body, 0x0004); // file_flags: CRC32 present
            push_vint(&mut body, unp_size);
            push_vint(&mut body, 0); // attributes
            body.extend_from_slice(&crc.to_le_bytes());
            push_vint(&mut body, 0x03); // compression info
            push_vint(&mut body, 1); // host os
            push_vint(&mut body, name.len() as u64);
            body.extend_from_slice(name.as_bytes());

            out.extend_from_slice(&0u32.to_le_bytes());
            push_vint(&mut out, body.len() as u64);
            out.extend_from_slice(&body);
            out.resize(out.len() + data_size as usize, 0xBB);
        }

        // ENDARC (type=5, flags=0)
        let mut end_body = Vec::new();
        push_vint(&mut end_body, 5);
        push_vint(&mut end_body, 0);
        out.extend_from_slice(&0u32.to_le_bytes());
        push_vint(&mut out, end_body.len() as u64);
        out.extend_from_slice(&end_body);
        out
    }

    fn encode_7z_number(out: &mut Vec<u8>, v: u64) {
        if v < 128 {
            out.push(v as u8);
        } else {
            // Use 9-byte full form (0xFF + 8 LE bytes) for simplicity & generality.
            out.push(0xFF);
            out.extend_from_slice(&v.to_le_bytes());
        }
    }

    fn build_7z_header_bytes(entry_name: &str, unp_size: u64, crc: u32, pack_size: u64) -> Vec<u8> {
        let mut h = Vec::new();
        h.push(0x01); // kHeader

        // kMainStreamsInfo
        h.push(0x04);
        h.push(0x06); // kPackInfo
        encode_7z_number(&mut h, 0); // pack_pos = 0
        encode_7z_number(&mut h, 1); // 1 pack stream
        h.push(0x09); // kSize
        encode_7z_number(&mut h, pack_size);
        h.push(0x00); // kEnd PackInfo

        h.push(0x07); // kUnpackInfo
        h.push(0x0B); // kFolder
        encode_7z_number(&mut h, 1); // 1 folder
        h.push(0x00); // internal
        encode_7z_number(&mut h, 1); // 1 coder
        h.push(0x01); // codec id len = 1, no complex, no attrs
        h.push(0x00); // Copy codec
        h.push(0x0C); // kCodersUnpackSize
        encode_7z_number(&mut h, unp_size);
        h.push(0x0A); // kCRC
        h.push(0x01); // all defined
        h.extend_from_slice(&crc.to_le_bytes());
        h.push(0x00); // kEnd UnpackInfo
        h.push(0x00); // kEnd MainStreamsInfo

        // kFilesInfo
        h.push(0x05);
        encode_7z_number(&mut h, 1); // 1 file
        let mut utf16 = Vec::new();
        utf16.push(0x00); // external = 0
        for u in entry_name.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        utf16.extend_from_slice(&0u16.to_le_bytes());
        h.push(0x11); // kName
        encode_7z_number(&mut h, utf16.len() as u64);
        h.extend_from_slice(&utf16);
        h.push(0x00); // kEnd FilesInfo

        h.push(0x00); // kEnd kHeader
        h
    }

    fn write_7z_header_fixture(
        entry_name: &str,
        unp_size: u64,
        crc: u32,
        lzma_encode_header: bool,
    ) -> Vec<u8> {
        let pack_payload = vec![0xCCu8; 24];
        let raw_header =
            build_7z_header_bytes(entry_name, unp_size, crc, pack_payload.len() as u64);

        let mut body = Vec::new();
        body.extend_from_slice(&pack_payload);

        let next_header: Vec<u8> = if !lzma_encode_header {
            raw_header
        } else {
            let mut lzma_with_hdr = Vec::new();
            {
                let opts = lzma_rust2::LzmaOptions::with_preset(1);
                let mut writer = lzma_rust2::LzmaWriter::new_use_header(
                    &mut lzma_with_hdr,
                    &opts,
                    Some(raw_header.len() as u64),
                )
                .unwrap();
                writer.write_all(&raw_header).unwrap();
                writer.finish().unwrap();
            }
            // Standard LZMA header is 5-byte props + 8-byte size; 7z stores props in coder attrs and raw stream after byte 13.
            let lzma_props = &lzma_with_hdr[..5];
            let lzma_stream = &lzma_with_hdr[13..];
            let encoded_pack_pos = body.len() as u64;
            body.extend_from_slice(lzma_stream);

            let mut enc = Vec::new();
            enc.push(0x17); // kEncodedHeader
            enc.push(0x06); // kPackInfo
            encode_7z_number(&mut enc, encoded_pack_pos);
            encode_7z_number(&mut enc, 1);
            enc.push(0x09); // kSize
            encode_7z_number(&mut enc, lzma_stream.len() as u64);
            enc.push(0x00);

            enc.push(0x07); // kUnpackInfo
            enc.push(0x0B); // kFolder
            encode_7z_number(&mut enc, 1);
            enc.push(0x00);
            encode_7z_number(&mut enc, 1);
            enc.push(0x20 | 0x03); // has_attrs + 3-byte codec id
            enc.extend_from_slice(&[0x03, 0x01, 0x01]); // LZMA
            encode_7z_number(&mut enc, 5);
            enc.extend_from_slice(lzma_props);
            enc.push(0x0C); // kCodersUnpackSize
            encode_7z_number(&mut enc, raw_header.len() as u64);
            enc.push(0x0A); // kCRC
            enc.push(0x01);
            enc.extend_from_slice(&crc32fast::hash(&raw_header).to_le_bytes());
            enc.push(0x00); // kEnd UnpackInfo
            enc.push(0x00); // kEnd StreamsInfo
            enc
        };

        let next_header_offset = body.len() as u64;
        let next_header_size = next_header.len() as u64;
        let next_header_crc = crc32fast::hash(&next_header);

        let mut start_info = [0u8; 20];
        start_info[0..8].copy_from_slice(&next_header_offset.to_le_bytes());
        start_info[8..16].copy_from_slice(&next_header_size.to_le_bytes());
        start_info[16..20].copy_from_slice(&next_header_crc.to_le_bytes());
        let start_crc = crc32fast::hash(&start_info);

        let mut out = Vec::new();
        out.extend_from_slice(&SEVENZ_SIG);
        out.extend_from_slice(&[0x00, 0x04]);
        out.extend_from_slice(&start_crc.to_le_bytes());
        out.extend_from_slice(&start_info);
        out.extend_from_slice(&body);
        out.extend_from_slice(&next_header);
        out
    }

    fn build_tar_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for &(name, data) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn build_tar_gz_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let tar_bytes = build_tar_bytes(entries);
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&tar_bytes).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn stage_a_header_crc_xray_matches_zip_zip64_rar4_rar5_7z_and_lazily_hashes_only_matching_sizes()
     {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let payload_zip = deterministic_bytes(70_000, 11);
        let payload_rar4 = deterministic_bytes(72_000, 22);
        let payload_rar5 = deterministic_bytes(74_000, 33);
        let payload_7z_raw = deterministic_bytes(76_000, 44);
        let payload_7z_lzma = deterministic_bytes(78_000, 55);
        let payload_z64 = deterministic_bytes(80_000, 66);

        let crc_zip = crc32fast::hash(&payload_zip);
        let crc_rar4 = crc32fast::hash(&payload_rar4);
        let crc_rar5 = crc32fast::hash(&payload_rar5);
        let crc_7z_raw = crc32fast::hash(&payload_7z_raw);
        let crc_7z_lzma = crc32fast::hash(&payload_7z_lzma);
        let crc_z64 = crc32fast::hash(&payload_z64);

        // 1. Real ZIP (stored + deflated) + Archive-to-Archive duplicate across backup2.zip
        fs::write(
            root.join("backup1.zip"),
            build_zip_bytes(
                &[
                    ("photos/zip_match.bin", &payload_zip, true),
                    (
                        "photos/arch_only.bin",
                        &deterministic_bytes(82_000, 77),
                        false,
                    ),
                ],
                false,
            ),
        )
        .unwrap();
        fs::write(
            root.join("backup2.zip"),
            build_zip_bytes(
                &[("copy/arch_only.bin", &deterministic_bytes(82_000, 77), true)],
                false,
            ),
        )
        .unwrap();
        // ZIP64 archive
        fs::write(
            root.join("zip64.zip"),
            build_zip_bytes(&[("z64.bin", &payload_z64, true)], true),
        )
        .unwrap();

        // 2. Synthetic RAR4 & RAR5
        fs::write(
            root.join("legacy.rar"),
            write_rar4_header_only_fixture(&[(
                "r4/item.bin",
                payload_rar4.len() as u64,
                crc_rar4,
                64,
            )]),
        )
        .unwrap();
        fs::write(
            root.join("modern.rar"),
            write_rar5_header_only_fixture(&[(
                "r5/item.bin",
                payload_rar5.len() as u64,
                crc_rar5,
                64,
            )]),
        )
        .unwrap();

        // 3. Synthetic 7z (raw kHeader + LZMA kEncodedHeader)
        fs::write(
            root.join("raw.7z"),
            write_7z_header_fixture(
                "raw7z/item.bin",
                payload_7z_raw.len() as u64,
                crc_7z_raw,
                false,
            ),
        )
        .unwrap();
        fs::write(
            root.join("enc.7z"),
            write_7z_header_fixture(
                "enc7z/item.bin",
                payload_7z_lzma.len() as u64,
                crc_7z_lzma,
                true,
            ),
        )
        .unwrap();

        // 4. Matching unpacked files on disk
        fs::write(root.join("unpacked_zip.bin"), &payload_zip).unwrap();
        fs::write(root.join("unpacked_z64.bin"), &payload_z64).unwrap();
        fs::write(root.join("unpacked_rar4.bin"), &payload_rar4).unwrap();
        fs::write(root.join("unpacked_rar5.bin"), &payload_rar5).unwrap();
        fs::write(root.join("unpacked_7z_raw.bin"), &payload_7z_raw).unwrap();
        fs::write(root.join("unpacked_7z_lzma.bin"), &payload_7z_lzma).unwrap();

        // 5. Non-matching unpacked files (different sizes -> MUST NOT be CRC32 hashed!)
        for i in 0..5 {
            fs::write(
                root.join(format!("unrelated_{i}.bin")),
                deterministic_bytes(90_000 + i * 1000, i as u8),
            )
            .unwrap();
        }

        // 6. DSM-isolated directories must be ignored
        fs::create_dir_all(root.join("#snapshot/s1")).unwrap();
        fs::write(root.join("#snapshot/s1/snap_zip.bin"), &payload_zip).unwrap();
        fs::create_dir_all(root.join("@eaDir/item")).unwrap();
        fs::write(root.join("@eaDir/item/meta.bin"), &payload_zip).unwrap();
        fs::create_dir_all(root.join("#recycle")).unwrap();
        fs::write(root.join("#recycle/recycled.bin"), &payload_zip).unwrap();

        let snap = scan_dir(root);
        let params = ArchiveDedupeParams::default();
        let cancel = AtomicBool::new(false);
        let report = find_archive_duplicates(
            &cancel,
            &snap,
            &params,
            None,
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.mode, DedupeMode::Archive);
        // Only the 6 unpacked files matching archived sizes should be CRC32-hashed, NOT the 5 unrelated files!
        assert_eq!(report.files_hashed, 6);
        assert_eq!(report.groups_count, 7);

        // Verify all expected CRC32 groups exist and archive entries are locked virtual keepers.
        for expected_crc in [
            crc_zip,
            crc_z64,
            crc_rar4,
            crc_rar5,
            crc_7z_raw,
            crc_7z_lzma,
        ] {
            let hash_tag = format!("crc32:{expected_crc:08x}");
            let grp = report
                .groups
                .iter()
                .find(|g| g.hash == hash_tag)
                .unwrap_or_else(|| panic!("missing group for {hash_tag}"));
            assert_eq!(grp.kind, DedupeGroupKind::ArchiveEntry);
            assert_eq!(grp.items.len(), 2);
            assert!(grp.items[0].virtual_archive_entry);
            assert!(grp.items[0].locked_keeper);
            assert!(grp.items[0].is_keeper);
            assert!(grp.items[0].archive_container.is_some());
            assert!(grp.items[0].path.contains("::"));
            assert!(!grp.items[1].virtual_archive_entry);
            assert!(!grp.items[1].locked_keeper);
            assert!(!grp.items[1].is_keeper);
        }

        // Archive-to-Archive group has 0 physical_reclaimable_bytes (both entries locked).
        let arch_only_crc = crc32fast::hash(&deterministic_bytes(82_000, 77));
        let arch_only_grp = report
            .groups
            .iter()
            .find(|g| g.hash == format!("crc32:{arch_only_crc:08x}"))
            .unwrap();
        assert_eq!(arch_only_grp.items.len(), 2);
        assert!(
            arch_only_grp
                .items
                .iter()
                .all(|i| i.virtual_archive_entry && i.locked_keeper)
        );
        assert_eq!(arch_only_grp.physical_reclaimable_bytes, 0);
    }

    #[test]
    fn stage_b_deep_stream_indexes_tar_gz_xz_zst_nested_zip_and_hits_sqlite_cache() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = Database::new_unchecked_for_test(db_dir.path()).unwrap();

        let inner_payload = deterministic_bytes(68_000, 91);
        let tar_payload = deterministic_bytes(69_000, 92);
        let xz_payload = deterministic_bytes(71_000, 93);
        let zst_payload = deterministic_bytes(73_000, 94);

        let inner_zip_bytes = build_zip_bytes(&[("deep/secret.bin", &inner_payload, true)], false);
        let tar_gz_bytes = build_tar_gz_bytes(&[
            ("top.bin", &tar_payload),
            ("nested/inner.zip", &inner_zip_bytes),
        ]);
        let tgz_path = root.join("bundle.tar.gz");
        fs::write(&tgz_path, &tar_gz_bytes).unwrap();

        // Also test .tar.xz and .tar.zst streaming
        let raw_tar_xz = build_tar_bytes(&[("xz_entry.bin", &xz_payload)]);
        let mut xz_out = Vec::new();
        {
            let mut writer =
                lzma_rust2::XzWriter::new(&mut xz_out, lzma_rust2::XzOptions::with_preset(1))
                    .unwrap();
            writer.write_all(&raw_tar_xz).unwrap();
            writer.finish().unwrap();
        }
        fs::write(root.join("extra.tar.xz"), &xz_out).unwrap();

        let raw_tar_zst = build_tar_bytes(&[("zst_entry.bin", &zst_payload)]);
        let zst_out = ruzstd::encoding::compress_to_vec(
            raw_tar_zst.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        fs::write(root.join("extra.tar.zst"), &zst_out).unwrap();

        // Unpacked files on disk matching inner nested zip entry, tar.gz entry, tar.xz, and tar.zst
        fs::write(root.join("unpacked_inner.bin"), &inner_payload).unwrap();
        fs::write(root.join("unpacked_top.bin"), &tar_payload).unwrap();
        fs::write(root.join("unpacked_xz.bin"), &xz_payload).unwrap();
        fs::write(root.join("unpacked_zst.bin"), &zst_payload).unwrap();

        let snap = scan_dir(root);
        let cancel = AtomicBool::new(false);

        // With nested_depth = 0, inner.zip inside bundle.tar.gz is NOT descended into.
        let params_depth0 = ArchiveDedupeParams {
            archive_mode: ArchiveMode::DeepStream,
            nested_depth: 0,
            ..Default::default()
        };
        let rep0 = find_archive_duplicates(
            &cancel,
            &snap,
            &params_depth0,
            None,
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(rep0.groups_count, 3);

        // Run 1 with nested_depth = 1 and SQLite DB: indexes inner.zip::deep/secret.bin too!
        let params_depth1 = ArchiveDedupeParams {
            archive_mode: ArchiveMode::DeepStream,
            nested_depth: 1,
            ..Default::default()
        };
        let rep1 = find_archive_duplicates(
            &cancel,
            &snap,
            &params_depth1,
            Some(&db),
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(rep1.groups_count, 4);
        let nested_crc = crc32fast::hash(&inner_payload);
        let nested_grp = rep1
            .groups
            .iter()
            .find(|g| g.hash == format!("crc32:{nested_crc:08x}"))
            .unwrap();
        assert!(
            nested_grp.items[0]
                .path
                .ends_with("bundle.tar.gz::nested/inner.zip::deep/secret.bin"),
            "unexpected nested path: {}",
            nested_grp.items[0].path
        );

        // Verify SQLite archive_entries persisted both depth=0 and depth=1 rows.
        let tgz_meta = fs::metadata(&tgz_path).unwrap();
        let (msec, mnsec) = crate::dedupe::meta_mtime(&tgz_meta);
        let cached = db
            .get_cached_archive_entries(&tgz_path.to_string_lossy(), tgz_meta.len(), msec, mnsec)
            .unwrap()
            .unwrap();
        assert!(
            cached
                .iter()
                .any(|r| r.depth == 0 && r.entry_path == "top.bin")
        );
        assert!(
            cached
                .iter()
                .any(|r| r.depth == 1 && r.entry_path == "nested/inner.zip::deep/secret.bin")
        );

        // Corrupt bundle.tar.gz bytes in-place with the SAME length and restore its exact mtime
        // to prove Run 2 hits SQLite cache without re-reading or re-decompressing the file!
        let orig_modified = tgz_meta.modified().unwrap();
        {
            let f = fs::OpenOptions::new().write(true).open(&tgz_path).unwrap();
            f.set_len(0).unwrap();
            let mut f = f;
            f.write_all(&vec![0u8; tgz_meta.len() as usize]).unwrap();
            f.set_modified(orig_modified).unwrap();
        }
        let after_meta = fs::metadata(&tgz_path).unwrap();
        let (after_sec, after_nsec) = crate::dedupe::meta_mtime(&after_meta);
        assert_eq!((after_sec, after_nsec), (msec, mnsec));

        let rep2 = find_archive_duplicates(
            &cancel,
            &snap,
            &params_depth1,
            Some(&db),
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(rep2.groups_count, 4);
        assert!(rep2.warnings.is_empty());
    }

    #[test]
    fn whole_only_mode_deduplicates_identical_whole_archives_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let payload = deterministic_bytes(70_000, 19);
        let zip_bytes = build_zip_bytes(&[("a.bin", &payload, false)], false);
        fs::write(root.join("arch_a.zip"), &zip_bytes).unwrap();
        fs::write(root.join("arch_b.zip"), &zip_bytes).unwrap();
        // Unpacked file of any size is ignored in WholeOnly mode.
        fs::write(root.join("unpacked_a.bin"), &payload).unwrap();
        fs::write(root.join("unpacked_b.bin"), &payload).unwrap();

        let snap = scan_dir(root);
        let cancel = AtomicBool::new(false);
        let params = ArchiveDedupeParams {
            archive_mode: ArchiveMode::WholeOnly,
            ..Default::default()
        };
        let report = find_archive_duplicates(
            &cancel,
            &snap,
            &params,
            None,
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.mode, DedupeMode::Archive);
        assert_eq!(report.groups_count, 1);
        assert_eq!(report.file_groups_count, 1);
        assert_eq!(report.groups[0].kind, DedupeGroupKind::File);
        assert_eq!(report.groups[0].items.len(), 2);
        assert!(!report.groups[0].items[0].virtual_archive_entry);
    }

    #[test]
    fn crafted_7z_u64_max_num_files_returns_err_without_panic_or_oom() {
        // Construct a syntactically valid 32-byte 7z start header pointing to a small
        // uncompressed kHeader whose kFilesInfo declares num_files = u64::MAX.
        let kheader: Vec<u8> = vec![
            0x01, // kHeader
            0x05, // kFilesInfo
            0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            0xFF, // u64::MAX in 7z variable int
            0x00, // kEnd of kFilesInfo
            0x00, // kEnd of kHeader
        ];
        let next_crc = crc32fast::hash(&kheader);
        let mut start_hdr_body = Vec::new();
        start_hdr_body.extend_from_slice(&0u64.to_le_bytes()); // NextHeaderOffset = 0 (at offset 32)
        start_hdr_body.extend_from_slice(&(kheader.len() as u64).to_le_bytes());
        start_hdr_body.extend_from_slice(&next_crc.to_le_bytes());
        let start_crc = crc32fast::hash(&start_hdr_body);

        let mut archive = Vec::new();
        archive.extend_from_slice(&SEVENZ_SIG);
        archive.extend_from_slice(&[0x00, 0x04]); // version
        archive.extend_from_slice(&start_crc.to_le_bytes());
        archive.extend_from_slice(&start_hdr_body);
        archive.extend_from_slice(&kheader);

        let budget = RamBudget::new(64 * 1024 * 1024);
        let cancel = AtomicBool::new(false);
        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        let mut cursor = Cursor::new(archive);
        let res = parse_7z_reader(&mut cursor, &budget, &cancel, &mut entries, &mut warnings);
        assert!(res.is_err(), "expected Err on crafted u64::MAX num_files");
    }

    #[test]
    fn crafted_zip64_overflow_offsets_return_err_or_warning_without_panic() {
        // Case A: ZIP64 Locator with zip64_eocd_off = u64::MAX - 10.
        let mut zip_eocd_overflow = Vec::new();
        // ZIP64 EOCD Locator (20 bytes)
        zip_eocd_overflow.extend_from_slice(&[0x50, 0x4b, 0x06, 0x07]);
        zip_eocd_overflow.extend_from_slice(&0u32.to_le_bytes());
        zip_eocd_overflow.extend_from_slice(&(u64::MAX - 10).to_le_bytes());
        zip_eocd_overflow.extend_from_slice(&1u32.to_le_bytes());
        // EOCD (22 bytes)
        zip_eocd_overflow.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        zip_eocd_overflow.extend_from_slice(&[0u8; 18]);

        let budget = RamBudget::new(64 * 1024 * 1024);
        let cancel = AtomicBool::new(false);
        let mut entries = Vec::new();
        let mut warnings = Vec::new();
        let mut cursor_a = Cursor::new(zip_eocd_overflow);
        let res_a = parse_zip_reader(
            &mut cursor_a,
            "",
            0,
            1,
            &budget,
            &cancel,
            &mut entries,
            &mut warnings,
        );
        assert!(res_a.is_err(), "expected Err on overflowing zip64_eocd_off");

        // Case B: Central Directory nested archive entry with ZIP64 local_header_offset = u64::MAX - 5.
        let mut zip_lfh_overflow = Vec::new();
        let name = b"nested.zip";
        let mut extra = Vec::new();
        extra.extend_from_slice(&0x0001u16.to_le_bytes()); // ZIP64 extra tag
        extra.extend_from_slice(&8u16.to_le_bytes());
        extra.extend_from_slice(&(u64::MAX - 5).to_le_bytes());

        let cd_off = zip_lfh_overflow.len() as u32;
        zip_lfh_overflow.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
        zip_lfh_overflow.extend_from_slice(&45u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&45u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u32.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&10u32.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&10u32.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&(name.len() as u16).to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u32.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(name);
        zip_lfh_overflow.extend_from_slice(&extra);
        let cd_size = (zip_lfh_overflow.len() as u32) - cd_off;

        zip_lfh_overflow.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&1u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&1u16.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&cd_size.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&cd_off.to_le_bytes());
        zip_lfh_overflow.extend_from_slice(&0u16.to_le_bytes());

        entries.clear();
        warnings.clear();
        let mut cursor_b = Cursor::new(zip_lfh_overflow);
        parse_zip_reader(
            &mut cursor_b,
            "",
            0,
            1,
            &budget,
            &cancel,
            &mut entries,
            &mut warnings,
        )
        .unwrap();
        assert!(
            warnings.iter().any(|w| w.contains("offset overflow")),
            "expected overflow warning, got: {warnings:?}"
        );
    }

    #[test]
    fn lzma2_and_xz_oversized_dict_rejected_within_ram_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        // 1. Craft a 7z archive with LZMA2 kEncodedHeader claiming props = [38] (exceeds 4 MiB).
        let pack_payload = vec![0x00u8; 16];
        let mut enc = Vec::new();
        enc.push(0x17); // kEncodedHeader
        enc.push(0x06); // kPackInfo
        encode_7z_number(&mut enc, 0); // pack_pos = 0
        encode_7z_number(&mut enc, 1); // 1 pack stream
        enc.push(0x09); // kSize
        encode_7z_number(&mut enc, pack_payload.len() as u64);
        enc.push(0x00); // kEnd PackInfo
        enc.push(0x07); // kUnpackInfo
        enc.push(0x0B); // kFolder
        encode_7z_number(&mut enc, 1); // 1 folder
        enc.push(0x00); // internal
        encode_7z_number(&mut enc, 1); // 1 coder
        enc.push(0x20 | 0x01); // has_attrs + 1-byte codec id
        enc.push(0x21); // LZMA2
        encode_7z_number(&mut enc, 1); // 1-byte props
        enc.push(38); // oversized dict_size prop
        enc.push(0x0C); // kCodersUnpackSize
        encode_7z_number(&mut enc, 64); // small unpack size so only dict check rejects
        enc.push(0x00); // kEnd UnpackInfo
        enc.push(0x00); // kEnd StreamsInfo

        let next_crc = crc32fast::hash(&enc);
        let mut start_info = [0u8; 20];
        start_info[0..8].copy_from_slice(&(pack_payload.len() as u64).to_le_bytes());
        start_info[8..16].copy_from_slice(&(enc.len() as u64).to_le_bytes());
        start_info[16..20].copy_from_slice(&next_crc.to_le_bytes());
        let start_crc = crc32fast::hash(&start_info);

        let mut crafted_7z = Vec::new();
        crafted_7z.extend_from_slice(&SEVENZ_SIG);
        crafted_7z.extend_from_slice(&[0x00, 0x04]);
        crafted_7z.extend_from_slice(&start_crc.to_le_bytes());
        crafted_7z.extend_from_slice(&start_info);
        crafted_7z.extend_from_slice(&pack_payload);
        crafted_7z.extend_from_slice(&enc);
        fs::write(root.join("oversized_lzma2.7z"), &crafted_7z).unwrap();

        // 2. Craft an .xz stream with preset 6 (8 MiB dictionary > max_archive_ram_mb = 4).
        let raw_tar = build_tar_bytes(&[("inside.bin", &deterministic_bytes(4096, 7))]);
        let mut xz_out = Vec::new();
        {
            let mut writer =
                lzma_rust2::XzWriter::new(&mut xz_out, lzma_rust2::XzOptions::with_preset(6))
                    .unwrap();
            writer.write_all(&raw_tar).unwrap();
            writer.finish().unwrap();
        }
        fs::write(root.join("oversized_dict.tar.xz"), &xz_out).unwrap();

        let snap = scan_dir(root);
        let params = ArchiveDedupeParams {
            archive_mode: ArchiveMode::DeepStream,
            max_archive_ram_mb: 4,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let report = find_archive_duplicates(
            &cancel,
            &snap,
            &params,
            None,
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.groups_count, 0);
        assert!(
            report.warnings.iter().any(|w| {
                let lower = w.to_ascii_lowercase();
                w.contains("oversized_lzma2.7z")
                    && (lower.contains("max_archive_ram_mb")
                        || lower.contains("dictionary")
                        || lower.contains("memory")
                        || lower.contains("mem"))
            }),
            "expected memory/dictionary warning for oversized 7z LZMA2 dict, got: {:?}",
            report.warnings
        );
        assert!(
            report.warnings.iter().any(|w| {
                let lower = w.to_ascii_lowercase();
                w.contains("oversized_dict.tar.xz")
                    && (lower.contains("max_archive_ram_mb")
                        || lower.contains("dictionary")
                        || lower.contains("memory")
                        || lower.contains("mem"))
            }),
            "expected memory/dictionary warning for oversized xz dict, got: {:?}",
            report.warnings
        );
    }

    #[test]
    fn archive_cache_reindexes_when_nested_depth_increases() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        let media = dir.path().join("media");
        fs::create_dir_all(&db_dir).unwrap();
        fs::create_dir_all(&media).unwrap();
        let db = Database::new_unchecked_for_test(&db_dir).unwrap();

        let payload = vec![0x5Au8; 70_000];
        let inner_zip_bytes = build_zip_bytes(&[("deep_photo.bin", &payload, false)], false);
        let outer_zip_bytes = build_zip_bytes(&[("inner.zip", &inner_zip_bytes, false)], false);
        fs::write(media.join("bundle.zip"), &outer_zip_bytes).unwrap();
        fs::write(media.join("loose_photo.bin"), &payload).unwrap();

        let scanner = Scanner::new(Arc::new(MockPlatform::default()));
        let snap = scanner.scan_path(&media, ScanOptions::default()).unwrap();
        let cancel = AtomicBool::new(false);

        // First pass: DeepStream with nested_depth = 0 caches depth-0 entries only.
        let p0 = ArchiveDedupeParams {
            archive_mode: ArchiveMode::DeepStream,
            nested_depth: 0,
            min_size: 65_536,
            ..Default::default()
        };
        let r0 = find_archive_duplicates(
            &cancel,
            &snap,
            &p0,
            Some(&db),
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(r0.groups_count, 0);

        // Second pass: DeepStream with nested_depth = 2 MUST NOT use the depth-0 cache;
        // it must re-index and discover the nested `inner.zip::deep_photo.bin` match!
        let p2 = ArchiveDedupeParams {
            archive_mode: ArchiveMode::DeepStream,
            nested_depth: 2,
            min_size: 65_536,
            ..Default::default()
        };
        let r2 = find_archive_duplicates(
            &cancel,
            &snap,
            &p2,
            Some(&db),
            &MockPlatform::default(),
            |_| {},
        )
        .unwrap();
        assert_eq!(r2.groups_count, 1);
        assert!(
            r2.groups[0]
                .items
                .iter()
                .any(|i| i.virtual_archive_entry && i.path.contains("deep_photo.bin")),
            "expected nested entry match after depth increase, got: {:?}",
            r2.groups[0].items
        );
    }
}

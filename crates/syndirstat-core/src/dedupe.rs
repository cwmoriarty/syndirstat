use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use sha2::Digest;

use crate::db::Database;
use crate::io_sched::{Cancelled, IoScheduler, ScheduledFile};
pub use crate::models::{
    CachedHashRow, DedupeGroupKind, DedupeProgress, DuplicateGroup, DuplicateItem, DuplicateReport,
    ExactDedupeParams, HashAlgo, ScanSnapshot,
};
use crate::platform::{ExtentSummary, PlatformOps};
use crate::tree::{NodeId, ScanTree};
use crate::volumes::lexical_clean;

const PARTIAL_CHUNK_BYTES: usize = 4096;
const XATTR_BLAKE3_KEY: &str = "user.syndirstat.blake3";
const DB_BATCH_SIZE: usize = 500;

#[derive(Debug, Clone)]
pub(crate) struct FileEntry {
    pub(crate) node_id: NodeId,
    pub(crate) parent_dir: Option<NodeId>,
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) scan_size: u64,
    pub(crate) allocated: u64,
    pub(crate) scan_mtime_sec: i64,
    pub(crate) scan_mtime_nsec: u32,
    pub(crate) lstat_dev: u64,
    pub(crate) lstat_ino: u64,
    pub(crate) in_recycle: bool,
}

#[derive(Debug, Clone)]
struct DirInfo {
    node_id: NodeId,
    parent_dir: Option<NodeId>,
    path: PathBuf,
    name: String,
    mtime: i64,
    dev: u64,
    ino: u64,
    in_recycle: bool,
    eligible: bool,
    effective_size: u64,
    effective_allocated: u64,
    user_file_count: u64,
    structural_sig: [u8; 32],
    direct_files: Vec<NodeId>,
    direct_dirs: Vec<NodeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadFailure {
    Mutated,
    IoError,
    Cancelled,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ExpectedFileMeta {
    pub(crate) node_id: NodeId,
    pub(crate) size: u64,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: u32,
}

struct PartialHashResult {
    node_id: NodeId,
    res: Result<u128, ReadFailure>,
}

struct FullHashResult {
    node_id: NodeId,
    dev: u64,
    ino: u64,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    res: Result<String, ReadFailure>,
}

struct ScopeCollection {
    files: Vec<FileEntry>,
    file_idx_by_id: HashMap<NodeId, usize>,
    dirs: Vec<DirInfo>,
    dir_idx_by_id: HashMap<NodeId, usize>,
}

/// Runs Tier 1 exact file and whole-folder duplicate detection over a scanned snapshot.
pub fn find_exact_duplicates(
    cancel: &AtomicBool,
    snap: &ScanSnapshot,
    params: &ExactDedupeParams,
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
        hash_algo: params.hash_algo,
        ..Default::default()
    };

    if check_cancelled(cancel, "filtering", 0, 0, 0, "", &on_progress)? {
        unreachable!();
    }

    on_progress(DedupeProgress {
        stage: "filtering".to_string(),
        active: true,
        ..Default::default()
    });

    let tree = &snap.tree;
    if tree.is_empty() {
        on_progress(DedupeProgress {
            stage: "complete".to_string(),
            active: false,
            ..Default::default()
        });
        return Ok(report);
    }

    let scan_root = lexical_clean(Path::new(&snap.root_path));
    let Some((scope_id, scope_path, initial_in_recycle)) = resolve_scope(tree, &scan_root, params)
    else {
        on_progress(DedupeProgress {
            stage: "complete".to_string(),
            active: false,
            ..Default::default()
        });
        return Ok(report);
    };

    let mut scope = collect_scope_tree(tree, scope_id, &scope_path, initial_in_recycle, params);
    report.files_examined = scope.files.len();

    if check_cancelled(cancel, "inspecting", 0, 0, 0, "", &on_progress)? {
        unreachable!();
    }

    // Stage 1: Bucket regular user files >= min_size (and > 0) by scan size.
    let mut size_buckets: HashMap<u64, Vec<usize>> = HashMap::new();
    for (idx, f) in scope.files.iter().enumerate() {
        if f.scan_size >= params.min_size && f.scan_size > 0 {
            size_buckets.entry(f.scan_size).or_default().push(idx);
        }
    }
    size_buckets.retain(|_, idxs| idxs.len() >= 2);

    on_progress(DedupeProgress {
        stage: "inspecting".to_string(),
        active: true,
        ..Default::default()
    });

    // Stage 2: lstat candidates, guard scan-to-dedupe mutations, and collapse (dev, ino) hardlinks.
    let mut verified_by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut inode_allocated: HashMap<(u64, u64), u64> = HashMap::new();
    let mut inode_members: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    let mut mutated_dirs: Vec<Option<NodeId>> = Vec::new();
    let mut verified_file_nodes: HashSet<NodeId> = HashSet::new();

    for (size, candidate_indices) in size_buckets {
        if check_cancelled(cancel, "inspecting", 0, 0, 0, "", &on_progress)? {
            unreachable!();
        }
        let mut by_inode: BTreeMap<(u64, u64), Vec<usize>> = BTreeMap::new();
        for idx in candidate_indices {
            let f = &mut scope.files[idx];
            if !verify_file_lstat(f) {
                mutated_dirs.push(f.parent_dir);
                continue;
            }
            verified_file_nodes.insert(f.node_id);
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
        for (key, mut indices) in by_inode {
            indices.sort_by(|&a, &b| compare_file_preference(&scope.files[a], &scope.files[b]));
            reps.push(indices[0]);
            inode_members.insert(key, indices);
        }
        verified_by_size.insert(size, reps);
    }

    for parent in mutated_dirs {
        mark_dir_chain_ineligible(parent, &mut scope.dirs, &scope.dir_idx_by_id);
    }

    // Stage 3: Cache lookup (single-lock SQLite batch preload) + Progressive Hashing.
    let mut file_digests: HashMap<NodeId, String> = HashMap::new();
    let mut pending_db_rows: Vec<CachedHashRow> = Vec::new();
    let mut stage3a_items: Vec<(ScheduledFile, ExpectedFileMeta)> = Vec::new();
    let mut stage3b_direct_items: Vec<(ScheduledFile, ExpectedFileMeta)> = Vec::new();

    let batch_cached_hashes: HashMap<String, String> = if let Some(database) = db {
        let mut owned_keys: Vec<(String, u64, i64, u32)> = Vec::new();
        for rep_indices in verified_by_size.values() {
            for &idx in rep_indices {
                let f = &scope.files[idx];
                owned_keys.push((
                    f.path.to_string_lossy().into_owned(),
                    f.scan_size,
                    f.scan_mtime_sec,
                    f.scan_mtime_nsec,
                ));
            }
        }
        let key_refs: Vec<(&str, u64, i64, u32)> = owned_keys
            .iter()
            .map(|(p, sz, ms, mns)| (p.as_str(), *sz, *ms, *mns))
            .collect();
        database
            .get_cached_hashes_batch(&key_refs, params.hash_algo.as_str())
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    for rep_indices in verified_by_size.values() {
        let mut cached_hits = Vec::new();
        let mut uncached = Vec::new();

        for &idx in rep_indices {
            let f = &scope.files[idx];
            let path_str = f.path.to_string_lossy();
            let cached_digest = if let Some(d) = batch_cached_hashes.get(path_str.as_ref()) {
                Some(d.clone())
            } else if params.xattr_cache {
                lookup_cached_digest(
                    &f.path,
                    f.scan_size,
                    f.scan_mtime_sec,
                    f.scan_mtime_nsec,
                    params.hash_algo,
                    true,
                    None,
                    &mut pending_db_rows,
                )
            } else {
                None
            };
            if let Some(digest) = cached_digest {
                cached_hits.push((f.node_id, digest));
            } else {
                uncached.push(idx);
            }
        }

        for (nid, digest) in cached_hits {
            file_digests.insert(nid, digest);
        }

        if uncached.is_empty() {
            continue;
        }

        // Only prune via Stage 3a partial hashes when no cached digest exists in this size bucket,
        // because cached entries do not store a 4KB+4KB partial digest to compare against.
        let had_cached = uncached.len() < rep_indices.len();
        for idx in uncached {
            let f = &scope.files[idx];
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
                stage3b_direct_items.push((sched, meta));
            } else {
                stage3a_items.push((sched, meta));
            }
        }
    }

    let scheduler = IoScheduler::new(platform, cancel);
    let mut files_hashed = 0usize;
    let mut bytes_hashed = 0u64;

    // Stage 3a: Partial 4 KB head + 4 KB tail xxHash3.
    let mut stage3b_items = stage3b_direct_items;
    if !stage3a_items.is_empty() {
        let sched_list: Vec<ScheduledFile> = stage3a_items.iter().map(|(s, _)| s.clone()).collect();
        let pool_mode = scheduler.classify_pool_mode(&sched_list);
        let meta_by_path: HashMap<PathBuf, ExpectedFileMeta> = stage3a_items
            .iter()
            .map(|(s, m)| (s.path.clone(), *m))
            .collect();

        on_progress(DedupeProgress {
            stage: "partial_hash".to_string(),
            files_done: 0,
            files_total: sched_list.len() as u64,
            bytes_hashed,
            pool_mode: pool_mode.as_str().to_string(),
            active: true,
            error: String::new(),
        });

        let partial_outcomes = scheduler
            .execute_reads(sched_list, |item, buf| {
                let meta = meta_by_path[&item.path];
                PartialHashResult {
                    node_id: meta.node_id,
                    res: partial_hash_file(item, &meta, cancel, buf),
                }
            })
            .map_err(|Cancelled| {
                emit_cancelled(
                    "partial_hash",
                    0,
                    0,
                    bytes_hashed,
                    pool_mode.as_str(),
                    &on_progress,
                );
                "deduplication cancelled".to_string()
            })?;

        if check_cancelled(
            cancel,
            "partial_hash",
            0,
            0,
            bytes_hashed,
            pool_mode.as_str(),
            &on_progress,
        )? {
            unreachable!();
        }

        let mut partial_buckets: HashMap<(u64, u128), Vec<(ScheduledFile, ExpectedFileMeta)>> =
            HashMap::new();
        for out in partial_outcomes {
            let Some(&idx) = scope.file_idx_by_id.get(&out.node_id) else {
                continue;
            };
            match out.res {
                Ok(digest128) => {
                    let f = &scope.files[idx];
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
                    partial_buckets
                        .entry((f.scan_size, digest128))
                        .or_default()
                        .push((sched, meta));
                }
                Err(ReadFailure::Cancelled) => {
                    emit_cancelled(
                        "partial_hash",
                        0,
                        0,
                        bytes_hashed,
                        pool_mode.as_str(),
                        &on_progress,
                    );
                    return Err("deduplication cancelled".to_string());
                }
                Err(ReadFailure::Mutated | ReadFailure::IoError) => {
                    let parent = scope.files[idx].parent_dir;
                    mark_dir_chain_ineligible(parent, &mut scope.dirs, &scope.dir_idx_by_id);
                }
            }
        }

        for (_key, bucket) in partial_buckets {
            if bucket.len() >= 2 {
                stage3b_items.extend(bucket);
            }
        }
    }

    // Stage 3b: Full content hash on surviving collisions.
    let mut last_pool_mode = String::new();
    if !stage3b_items.is_empty() {
        let (done, hashed_bytes, mode_str) = run_full_hash_batch(
            &scheduler,
            &stage3b_items,
            params,
            cancel,
            &mut scope,
            &mut file_digests,
            &mut pending_db_rows,
            db,
            "full_hash",
            &on_progress,
        )?;
        files_hashed += done;
        bytes_hashed += hashed_bytes;
        last_pool_mode = mode_str;
    }

    // Propagate file digests across hardlink siblings so Pass 4b can reuse Stage 3 digests.
    for (inode_key, members) in &inode_members {
        if members.len() <= 1 {
            continue;
        }
        let found_digest = members
            .iter()
            .find_map(|&idx| file_digests.get(&scope.files[idx].node_id).cloned());
        if let Some(digest) = found_digest {
            for &idx in members {
                let nid = scope.files[idx].node_id;
                file_digests.entry(nid).or_insert_with(|| digest.clone());
                verified_file_nodes.insert(nid);
            }
        }
        let _ = inode_key;
    }

    // Stage 4: Two-Pass Sidecar-Safe Whole-Folder Rollup.
    if check_cancelled(
        cancel,
        "folder_rollup",
        files_hashed as u64,
        files_hashed as u64,
        bytes_hashed,
        &last_pool_mode,
        &on_progress,
    )? {
        unreachable!();
    }

    on_progress(DedupeProgress {
        stage: "folder_rollup".to_string(),
        files_done: files_hashed as u64,
        files_total: files_hashed as u64,
        bytes_hashed,
        pool_mode: last_pool_mode.clone(),
        active: true,
        error: String::new(),
    });

    // Pass 4a: Bucket eligible directories with total_size >= min_size (and > 0) by structural signature.
    let min_folder_size = params.min_size.max(1);
    let mut pass4a_buckets: HashMap<([u8; 32], u64), Vec<usize>> = HashMap::new();
    for (dir_idx, d) in scope.dirs.iter().enumerate() {
        if d.eligible && d.user_file_count >= 1 && d.effective_size >= min_folder_size {
            pass4a_buckets
                .entry((d.structural_sig, d.effective_size))
                .or_default()
                .push(dir_idx);
        }
    }
    pass4a_buckets.retain(|_, v| v.len() >= 2);

    let mut candidate_dir_indices: HashSet<usize> = HashSet::new();
    for idxs in pass4a_buckets.values() {
        for &idx in idxs {
            candidate_dir_indices.insert(idx);
        }
    }

    // Pass 4b: Hash any unhashed regular user files inside candidate directories (including < min_size and 0-byte).
    let mut folder_groups: Vec<(DuplicateGroup, u64, u64, u64)> = Vec::new();
    let mut suppressed_file_nodes: HashSet<NodeId> = HashSet::new();
    let mut extent_cache: HashMap<PathBuf, ExtentSummary> = HashMap::new();

    if !candidate_dir_indices.is_empty() {
        let subtree_dir_indices =
            collect_subtree_dir_indices(&candidate_dir_indices, &scope.dirs, &scope.dir_idx_by_id);

        let mut pass4b_lstat_mutated = Vec::new();
        let mut pass4b_to_hash: Vec<(ScheduledFile, ExpectedFileMeta)> = Vec::new();
        let mut seen_pass4b_nodes: HashSet<NodeId> = HashSet::new();

        for &dir_idx in &subtree_dir_indices {
            if !scope.dirs[dir_idx].eligible {
                continue;
            }
            let direct_files = scope.dirs[dir_idx].direct_files.clone();
            for fid in direct_files {
                if !seen_pass4b_nodes.insert(fid) {
                    continue;
                }
                if file_digests.contains_key(&fid) {
                    continue;
                }
                let Some(&f_idx) = scope.file_idx_by_id.get(&fid) else {
                    continue;
                };
                if !verified_file_nodes.contains(&fid) {
                    let f = &mut scope.files[f_idx];
                    if !verify_file_lstat(f) {
                        pass4b_lstat_mutated.push(f.parent_dir);
                        continue;
                    }
                    verified_file_nodes.insert(fid);
                }

                let f = &scope.files[f_idx];
                if f.scan_size > 0
                    && let Some(digest) = lookup_cached_digest(
                        &f.path,
                        f.scan_size,
                        f.scan_mtime_sec,
                        f.scan_mtime_nsec,
                        params.hash_algo,
                        params.xattr_cache,
                        db,
                        &mut pending_db_rows,
                    )
                {
                    file_digests.insert(fid, digest);
                    continue;
                }

                pass4b_to_hash.push((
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
                ));
            }
        }

        for parent in pass4b_lstat_mutated {
            mark_dir_chain_ineligible(parent, &mut scope.dirs, &scope.dir_idx_by_id);
        }

        if !pass4b_to_hash.is_empty() {
            let (done, hashed_bytes, mode_str) = run_full_hash_batch(
                &scheduler,
                &pass4b_to_hash,
                params,
                cancel,
                &mut scope,
                &mut file_digests,
                &mut pending_db_rows,
                db,
                "folder_rollup",
                &on_progress,
            )?;
            files_hashed += done;
            bytes_hashed += hashed_bytes;
            if !mode_str.is_empty() {
                last_pool_mode = mode_str;
            }
        }

        // Compute bottom-up BLAKE3 content signatures across subtree_dir_indices.
        // `scope.dirs` is already in post-order (children appear before parents).
        let mut dir_content_hashes: HashMap<NodeId, [u8; 32]> = HashMap::new();
        for dir_idx in 0..scope.dirs.len() {
            if !subtree_dir_indices.contains(&dir_idx) {
                continue;
            }
            let d = &scope.dirs[dir_idx];
            if !d.eligible {
                continue;
            }

            if let Some(sig) = compute_dir_content_hash(
                d,
                &scope.files,
                &scope.file_idx_by_id,
                &scope.dirs,
                &scope.dir_idx_by_id,
                &file_digests,
                &dir_content_hashes,
            ) {
                dir_content_hashes.insert(d.node_id, sig);
            } else {
                let parent = d.parent_dir;
                scope.dirs[dir_idx].eligible = false;
                mark_dir_chain_ineligible(parent, &mut scope.dirs, &scope.dir_idx_by_id);
            }
        }

        // Bucket verified candidate directories by (content_hash, effective_size).
        let mut content_buckets: HashMap<([u8; 32], u64), Vec<usize>> = HashMap::new();
        for &dir_idx in &candidate_dir_indices {
            let d = &scope.dirs[dir_idx];
            if !d.eligible {
                continue;
            }
            if let Some(&sig) = dir_content_hashes.get(&d.node_id) {
                content_buckets
                    .entry((sig, d.effective_size))
                    .or_default()
                    .push(dir_idx);
            }
        }
        content_buckets.retain(|_, v| v.len() >= 2);

        // Maximal subtree rollup pruning: prune child groups whose parent directories all belong
        // to an equal-cardinality folder group.
        type FolderBucket = (([u8; 32], u64), Vec<usize>);
        let mut raw_groups: Vec<FolderBucket> = content_buckets.into_iter().collect();
        let dirs_ref = &scope.dirs;
        let dir_to_group_membership: HashMap<NodeId, (usize, usize)> = raw_groups
            .iter()
            .enumerate()
            .flat_map(|(g_idx, (_, members))| {
                let card = members.len();
                members
                    .iter()
                    .map(move |&d_idx| (dirs_ref[d_idx].node_id, (g_idx, card)))
            })
            .collect();

        raw_groups.retain(|(_, members)| {
            let child_card = members.len();
            let mut parent_group_idx: Option<usize> = None;
            for &d_idx in members {
                let Some(parent_id) = scope.dirs[d_idx].parent_dir else {
                    return true;
                };
                let Some(&(pg_idx, p_card)) = dir_to_group_membership.get(&parent_id) else {
                    return true;
                };
                if p_card != child_card {
                    return true;
                }
                match parent_group_idx {
                    None => parent_group_idx = Some(pg_idx),
                    Some(prev) if prev != pg_idx => return true,
                    Some(_) => {}
                }
            }
            false
        });

        // Sort each surviving group's members first so we know every non-keeper directory node
        // and can avoid double-counting nested multi-cardinality groups in top-level report totals.
        for (_, member_indices) in &mut raw_groups {
            member_indices.sort_by(|&a, &b| compare_dir_preference(&scope.dirs[a], &scope.dirs[b]));
        }
        let non_keeper_dir_nodes: HashSet<NodeId> = raw_groups
            .iter()
            .flat_map(|(_, member_indices)| {
                member_indices
                    .iter()
                    .skip(1)
                    .map(|&d_idx| scope.dirs[d_idx].node_id)
            })
            .collect();

        // Build surviving Folder DuplicateGroups and collect suppressed file nodes.
        for ((sig, folder_size), member_indices) in raw_groups {
            // Collect per-folder relative file lists for shared-extent analysis & suppression.
            let mut per_folder_files: Vec<Vec<(String, NodeId)>> =
                Vec::with_capacity(member_indices.len());
            for &d_idx in &member_indices {
                let mut rel_files = Vec::new();
                collect_dir_relative_files(
                    d_idx,
                    "",
                    &scope.dirs,
                    &scope.dir_idx_by_id,
                    &scope.files,
                    &scope.file_idx_by_id,
                    &mut rel_files,
                );
                rel_files.sort_by(|a, b| a.0.cmp(&b.0));
                for &(_, fid) in &rel_files {
                    suppressed_file_nodes.insert(fid);
                }
                per_folder_files.push(rel_files);
            }

            let mut folder_shared_flags = vec![false; member_indices.len()];
            let mut folder_non_shared_bytes = vec![folder_size; member_indices.len()];
            let mut all_files_reflinked =
                params.detect_shared_extents && !per_folder_files[0].is_empty();

            if params.detect_shared_extents {
                for (m_pos, rel_files) in per_folder_files.iter().enumerate() {
                    let mut folder_has_shared = false;
                    let mut folder_non_shared = 0u64;
                    for (_, fid) in rel_files {
                        let f = &scope.files[scope.file_idx_by_id[fid]];
                        let ext = inspect_cached_extent(
                            platform,
                            &mut extent_cache,
                            &f.path,
                            f.scan_size,
                        );
                        if ext.shared_bytes > 0 {
                            folder_has_shared = true;
                        }
                        folder_non_shared = folder_non_shared
                            .saturating_add(ext.physical_non_shared.min(f.scan_size));
                    }
                    folder_shared_flags[m_pos] = folder_has_shared;
                    folder_non_shared_bytes[m_pos] = folder_non_shared;
                }

                // A folder group is already_reflinked iff every non-zero-byte file position across
                // all copies has identical non-None extent_digest and shared_bytes == file_size.
                let file_slots = per_folder_files[0].len();
                let mut saw_non_empty_file = false;
                for slot in 0..file_slots {
                    let first_fid = per_folder_files[0][slot].1;
                    let first_file = &scope.files[scope.file_idx_by_id[&first_fid]];
                    if first_file.scan_size == 0 {
                        continue;
                    }
                    saw_non_empty_file = true;
                    let first_ext = inspect_cached_extent(
                        platform,
                        &mut extent_cache,
                        &first_file.path,
                        first_file.scan_size,
                    );
                    let Some(expected_digest) = first_ext.extent_digest else {
                        all_files_reflinked = false;
                        break;
                    };
                    if first_ext.shared_bytes < first_file.scan_size {
                        all_files_reflinked = false;
                        break;
                    }
                    for rel_files in per_folder_files.iter().skip(1) {
                        let fid = rel_files[slot].1;
                        let f = &scope.files[scope.file_idx_by_id[&fid]];
                        let ext = inspect_cached_extent(
                            platform,
                            &mut extent_cache,
                            &f.path,
                            f.scan_size,
                        );
                        if ext.extent_digest != Some(expected_digest)
                            || ext.shared_bytes < f.scan_size
                        {
                            all_files_reflinked = false;
                            break;
                        }
                    }
                    if !all_files_reflinked {
                        break;
                    }
                }
                if !saw_non_empty_file {
                    all_files_reflinked = false;
                }
            }

            let items: Vec<DuplicateItem> = member_indices
                .iter()
                .enumerate()
                .map(|(idx, &d_idx)| {
                    let d = &scope.dirs[d_idx];
                    DuplicateItem {
                        path: d.path.to_string_lossy().into_owned(),
                        name: d.name.clone(),
                        size: d.effective_size,
                        allocated: d.effective_allocated,
                        mtime: d.mtime,
                        dev: d.dev,
                        ino: d.ino,
                        shared_extents: folder_shared_flags[idx],
                        in_recycle: d.in_recycle,
                        is_keeper: idx == 0,
                        locked_keeper: false,
                        physical_non_shared: Some(if all_files_reflinked {
                            0
                        } else if params.detect_shared_extents {
                            folder_non_shared_bytes[idx]
                        } else {
                            d.effective_size
                        }),
                        ..Default::default()
                    }
                })
                .collect();

            let copy_count = items.len() as u64;
            let reclaimable_bytes = folder_size.saturating_mul(copy_count.saturating_sub(1));
            let physical_reclaimable_bytes = if all_files_reflinked {
                0
            } else if params.detect_shared_extents {
                folder_non_shared_bytes.iter().skip(1).copied().sum()
            } else {
                reclaimable_bytes
            };

            let hash_hex = blake3::Hash::from(sig).to_hex().to_string();
            let dir_file_count = scope.dirs[member_indices[0]].user_file_count;
            let id = format!("folder:{folder_size}:{}", &hash_hex[..16]);

            let mut uncovered_reclaimable = 0u64;
            let mut uncovered_physical = 0u64;
            let mut uncovered_dup_files = 0u64;
            for (m_pos, &d_idx) in member_indices.iter().enumerate().skip(1) {
                if has_ancestor_in_set(
                    d_idx,
                    &scope.dirs,
                    &scope.dir_idx_by_id,
                    &non_keeper_dir_nodes,
                ) {
                    continue;
                }
                uncovered_reclaimable = uncovered_reclaimable.saturating_add(folder_size);
                if !all_files_reflinked {
                    let phys = if params.detect_shared_extents {
                        folder_non_shared_bytes[m_pos]
                    } else {
                        folder_size
                    };
                    uncovered_physical = uncovered_physical.saturating_add(phys);
                }
                uncovered_dup_files = uncovered_dup_files.saturating_add(dir_file_count);
            }

            folder_groups.push((
                DuplicateGroup {
                    id,
                    kind: DedupeGroupKind::Folder,
                    hash: hash_hex,
                    size: folder_size,
                    reclaimable_bytes,
                    physical_reclaimable_bytes,
                    already_reflinked: all_files_reflinked,
                    items,
                    ..Default::default()
                },
                uncovered_dup_files,
                uncovered_reclaimable,
                uncovered_physical,
            ));
        }
    }

    // Build loose File DuplicateGroups (excluding files covered by rolled-up folders, and
    // collapsing hardlinks by (dev, ino)).
    let mut file_buckets: HashMap<(String, u64), Vec<usize>> = HashMap::new();
    for f in &scope.files {
        if f.scan_size < params.min_size || f.scan_size == 0 {
            continue;
        }
        if suppressed_file_nodes.contains(&f.node_id) {
            continue;
        }
        if let Some(digest) = file_digests.get(&f.node_id) {
            let idx = scope.file_idx_by_id[&f.node_id];
            file_buckets
                .entry((digest.clone(), f.scan_size))
                .or_default()
                .push(idx);
        }
    }

    let mut file_groups: Vec<DuplicateGroup> = Vec::new();
    for ((digest, size), indices) in file_buckets {
        let mut by_inode: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
        for idx in indices {
            let f = &scope.files[idx];
            by_inode
                .entry((f.lstat_dev, f.lstat_ino))
                .or_default()
                .push(idx);
        }
        if by_inode.len() < 2 {
            continue;
        }

        let mut reps: Vec<usize> = by_inode
            .into_values()
            .map(|mut grp| {
                grp.sort_by(|&a, &b| compare_file_preference(&scope.files[a], &scope.files[b]));
                grp[0]
            })
            .collect();

        reps.sort_by(|&a, &b| compare_file_preference(&scope.files[a], &scope.files[b]));

        let mut ext_summaries = Vec::with_capacity(reps.len());
        if params.detect_shared_extents {
            for &idx in &reps {
                let f = &scope.files[idx];
                ext_summaries.push(inspect_cached_extent(
                    platform,
                    &mut extent_cache,
                    &f.path,
                    f.scan_size,
                ));
            }
        }

        let already_reflinked = params.detect_shared_extents
            && ext_summaries.first().is_some_and(|first| {
                first.extent_digest.is_some()
                    && first.shared_bytes >= size
                    && ext_summaries
                        .iter()
                        .all(|s| s.extent_digest == first.extent_digest && s.shared_bytes >= size)
            });

        let items: Vec<DuplicateItem> = reps
            .iter()
            .enumerate()
            .map(|(i, &idx)| {
                let f = &scope.files[idx];
                let allocated = inode_allocated
                    .get(&(f.lstat_dev, f.lstat_ino))
                    .copied()
                    .unwrap_or(f.allocated);
                let shared_extents = params.detect_shared_extents
                    && ext_summaries.get(i).is_some_and(|s| s.shared_bytes > 0);
                DuplicateItem {
                    path: f.path.to_string_lossy().into_owned(),
                    name: f.name.clone(),
                    size: f.scan_size,
                    allocated,
                    mtime: f.scan_mtime_sec,
                    dev: f.lstat_dev,
                    ino: f.lstat_ino,
                    shared_extents,
                    in_recycle: f.in_recycle,
                    is_keeper: i == 0,
                    locked_keeper: false,
                    physical_non_shared: Some(if already_reflinked {
                        0
                    } else if params.detect_shared_extents {
                        ext_summaries
                            .get(i)
                            .map(|s| s.physical_non_shared.min(size))
                            .unwrap_or(size)
                    } else {
                        size
                    }),
                    ..Default::default()
                }
            })
            .collect();

        let copy_count = items.len() as u64;
        let reclaimable_bytes = size.saturating_mul(copy_count.saturating_sub(1));
        let physical_reclaimable_bytes = if already_reflinked {
            0
        } else if params.detect_shared_extents {
            ext_summaries
                .iter()
                .skip(1)
                .map(|s| s.physical_non_shared.min(size))
                .sum()
        } else {
            reclaimable_bytes
        };

        let short_hash = &digest[..digest.len().min(16)];
        let id = format!("file:{size}:{short_hash}");
        file_groups.push(DuplicateGroup {
            id,
            kind: DedupeGroupKind::File,
            hash: digest,
            size,
            reclaimable_bytes,
            physical_reclaimable_bytes,
            already_reflinked,
            items,
            ..Default::default()
        });
    }

    flush_db_cache(db, &mut pending_db_rows);

    let mut dup_files_count = 0usize;
    let mut total_reclaimable = 0u64;
    let mut total_physical_reclaimable = 0u64;
    let mut all_groups = Vec::with_capacity(folder_groups.len() + file_groups.len());
    for (g, folder_dup_files, uncovered_reclaimable, uncovered_physical) in folder_groups {
        dup_files_count += folder_dup_files as usize;
        total_reclaimable = total_reclaimable.saturating_add(uncovered_reclaimable);
        total_physical_reclaimable = total_physical_reclaimable.saturating_add(uncovered_physical);
        report.folder_groups_count += 1;
        all_groups.push(g);
    }
    for g in file_groups {
        dup_files_count += g.items.len().saturating_sub(1);
        total_reclaimable = total_reclaimable.saturating_add(g.reclaimable_bytes);
        total_physical_reclaimable =
            total_physical_reclaimable.saturating_add(g.physical_reclaimable_bytes);
        report.file_groups_count += 1;
        all_groups.push(g);
    }

    all_groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.kind.cmp(&a.kind))
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.hash.cmp(&b.hash))
    });

    report.reclaimable_bytes = total_reclaimable;
    report.physical_reclaimable_bytes = total_physical_reclaimable;
    report.groups_count = all_groups.len();
    report.duplicate_files_count = dup_files_count;
    report.files_hashed = files_hashed;
    report.duration_secs = started.elapsed().as_secs_f64();
    report.groups = all_groups;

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

fn has_ancestor_in_set(
    dir_idx: usize,
    dirs: &[DirInfo],
    dir_idx_by_id: &HashMap<NodeId, usize>,
    set: &HashSet<NodeId>,
) -> bool {
    let mut cur = dirs[dir_idx].parent_dir;
    while let Some(pid) = cur {
        if set.contains(&pid) {
            return true;
        }
        cur = dir_idx_by_id
            .get(&pid)
            .and_then(|&idx| dirs[idx].parent_dir);
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn run_full_hash_batch(
    scheduler: &IoScheduler<'_>,
    items: &[(ScheduledFile, ExpectedFileMeta)],
    params: &ExactDedupeParams,
    cancel: &AtomicBool,
    scope: &mut ScopeCollection,
    file_digests: &mut HashMap<NodeId, String>,
    pending_db_rows: &mut Vec<CachedHashRow>,
    db: Option<&Database>,
    stage_name: &str,
    on_progress: &(impl Fn(DedupeProgress) + Send + Sync),
) -> Result<(usize, u64, String), String> {
    let sched_list: Vec<ScheduledFile> = items.iter().map(|(s, _)| s.clone()).collect();
    let total = sched_list.len() as u64;
    let pool_mode = scheduler.classify_pool_mode(&sched_list);
    let pool_mode_str = pool_mode.as_str().to_string();

    let meta_by_path: HashMap<PathBuf, ExpectedFileMeta> =
        items.iter().map(|(s, m)| (s.path.clone(), *m)).collect();

    on_progress(DedupeProgress {
        stage: stage_name.to_string(),
        files_done: 0,
        files_total: total,
        bytes_hashed: 0,
        pool_mode: pool_mode_str.clone(),
        active: true,
        error: String::new(),
    });

    let done_counter = AtomicUsize::new(0);
    let bytes_counter = AtomicU64::new(0);
    let algo = params.hash_algo;
    let xattr_cache = params.xattr_cache;

    let outcomes = scheduler
        .execute_reads(sched_list, |item, buf| {
            let meta = meta_by_path[&item.path];
            let res = full_hash_file(item, &meta, algo, cancel, buf);
            if let Ok(ref digest) = res {
                if xattr_cache && algo == HashAlgo::Blake3 && meta.size > 0 {
                    write_xattr_digest(
                        &item.path,
                        meta.size,
                        meta.mtime_sec,
                        meta.mtime_nsec,
                        digest,
                    );
                }
                if meta.size > 0 {
                    bytes_counter.fetch_add(meta.size, Ordering::Relaxed);
                }
            }
            let done_now = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
            if done_now == total as usize || done_now.is_multiple_of(64) {
                on_progress(DedupeProgress {
                    stage: stage_name.to_string(),
                    files_done: done_now as u64,
                    files_total: total,
                    bytes_hashed: bytes_counter.load(Ordering::Relaxed),
                    pool_mode: pool_mode_str.clone(),
                    active: true,
                    error: String::new(),
                });
            }
            FullHashResult {
                node_id: meta.node_id,
                dev: item.dev,
                ino: item.ino,
                size: meta.size,
                mtime_sec: meta.mtime_sec,
                mtime_nsec: meta.mtime_nsec,
                res,
            }
        })
        .map_err(|Cancelled| {
            emit_cancelled(
                stage_name,
                done_counter.load(Ordering::Relaxed) as u64,
                total,
                bytes_counter.load(Ordering::Relaxed),
                &pool_mode_str,
                on_progress,
            );
            "deduplication cancelled".to_string()
        })?;

    if check_cancelled(
        cancel,
        stage_name,
        done_counter.load(Ordering::Relaxed) as u64,
        total,
        bytes_counter.load(Ordering::Relaxed),
        &pool_mode_str,
        on_progress,
    )? {
        unreachable!();
    }

    let mut hashed_nonzero_count = 0usize;
    let mut mutated_parents = Vec::new();
    for out in outcomes {
        match out.res {
            Ok(digest) => {
                file_digests.insert(out.node_id, digest.clone());
                if out.size > 0 {
                    hashed_nonzero_count += 1;
                    if let Some(&idx) = scope.file_idx_by_id.get(&out.node_id) {
                        let path_str = scope.files[idx].path.to_string_lossy().into_owned();
                        pending_db_rows.push(CachedHashRow {
                            path: path_str,
                            size: out.size,
                            mtime_sec: out.mtime_sec,
                            mtime_nsec: out.mtime_nsec,
                            algo: algo.as_str().to_string(),
                            digest,
                        });
                        if pending_db_rows.len() >= DB_BATCH_SIZE {
                            flush_db_cache(db, pending_db_rows);
                        }
                    }
                }
                let _ = (out.dev, out.ino);
            }
            Err(ReadFailure::Cancelled) => {
                emit_cancelled(
                    stage_name,
                    done_counter.load(Ordering::Relaxed) as u64,
                    total,
                    bytes_counter.load(Ordering::Relaxed),
                    &pool_mode_str,
                    on_progress,
                );
                return Err("deduplication cancelled".to_string());
            }
            Err(ReadFailure::Mutated | ReadFailure::IoError) => {
                if let Some(&idx) = scope.file_idx_by_id.get(&out.node_id) {
                    mutated_parents.push(scope.files[idx].parent_dir);
                }
            }
        }
    }

    for parent in mutated_parents {
        mark_dir_chain_ineligible(parent, &mut scope.dirs, &scope.dir_idx_by_id);
    }

    flush_db_cache(db, pending_db_rows);
    Ok((
        hashed_nonzero_count,
        bytes_counter.load(Ordering::Relaxed),
        pool_mode_str,
    ))
}

fn check_cancelled(
    cancel: &AtomicBool,
    stage: &str,
    files_done: u64,
    files_total: u64,
    bytes_hashed: u64,
    pool_mode: &str,
    on_progress: &impl Fn(DedupeProgress),
) -> Result<bool, String> {
    if cancel.load(Ordering::Acquire) {
        emit_cancelled(
            stage,
            files_done,
            files_total,
            bytes_hashed,
            pool_mode,
            on_progress,
        );
        return Err("deduplication cancelled".to_string());
    }
    Ok(false)
}

fn emit_cancelled(
    stage: &str,
    files_done: u64,
    files_total: u64,
    bytes_hashed: u64,
    pool_mode: &str,
    on_progress: &impl Fn(DedupeProgress),
) {
    on_progress(DedupeProgress {
        stage: stage.to_string(),
        files_done,
        files_total,
        bytes_hashed,
        pool_mode: pool_mode.to_string(),
        active: false,
        error: "cancelled".to_string(),
    });
}

pub(crate) fn collect_matching_files<F>(
    tree: &ScanTree,
    scan_root: &Path,
    scope_path: Option<&str>,
    ignore_eadir: bool,
    include_recycle: bool,
    mut predicate: F,
) -> (usize, Vec<FileEntry>)
where
    F: FnMut(&[u8], u64) -> bool,
{
    let params = ExactDedupeParams {
        scope_path: scope_path.map(str::to_string),
        ignore_eadir,
        include_recycle,
        ..ExactDedupeParams::default()
    };
    let Some((scope_id, resolved_path, initial_in_recycle)) =
        resolve_scope(tree, scan_root, &params)
    else {
        return (0, Vec::new());
    };

    let mut examined = 0usize;
    let mut files = Vec::new();
    let mut stack = vec![(
        scope_id,
        resolved_path,
        initial_in_recycle || tree.node(scope_id).is_recycle(),
    )];

    while let Some((dir_id, dir_path, in_recycle)) = stack.pop() {
        let node = tree.node(dir_id);
        if !node.is_dir() {
            continue;
        }
        let mut subdirs = Vec::new();
        for &cid in tree.children(dir_id) {
            let cnode = tree.node(cid);
            let cname_bytes = tree.name_bytes(cid);
            if cnode.is_dir() {
                if is_eadir_name(cname_bytes) && params.ignore_eadir {
                    continue;
                }
                let mut cpath = dir_path.clone();
                push_name_bytes(&mut cpath, cname_bytes);
                if is_excluded_dsm_dir(
                    cname_bytes,
                    &cpath,
                    params.ignore_eadir,
                    params.include_recycle,
                ) {
                    continue;
                }
                let c_recycle = in_recycle || cnode.is_recycle() || cname_bytes == b"#recycle";
                subdirs.push((cid, cpath, c_recycle));
            } else {
                if is_volume_root_entry_in_dir(cname_bytes, &dir_path) {
                    continue;
                }
                examined += 1;
                if predicate(cname_bytes, cnode.size) {
                    let mut cpath = dir_path.clone();
                    push_name_bytes(&mut cpath, cname_bytes);
                    files.push(FileEntry {
                        node_id: cid,
                        parent_dir: Some(dir_id),
                        path: cpath,
                        name: tree.name_lossy(cid).into_owned(),
                        scan_size: cnode.size,
                        allocated: cnode.allocated,
                        scan_mtime_sec: cnode.mtime,
                        scan_mtime_nsec: cnode.mtime_nsec,
                        lstat_dev: tree.dev(cid).unwrap_or(0),
                        lstat_ino: cnode.ino,
                        in_recycle,
                    });
                }
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
    }

    (examined, files)
}

fn is_volume_root_entry_in_dir(name: &[u8], parent_dir: &Path) -> bool {
    if name.starts_with(b"@") {
        let mut comps = parent_dir.components();
        if matches!(comps.next(), Some(Component::RootDir))
            && let Some(Component::Normal(vol)) = comps.next()
            && comps.next().is_none()
            && is_volume_dir_name(&os_str_bytes(vol))
        {
            return true;
        }
    }
    false
}

fn resolve_scope(
    tree: &ScanTree,
    scan_root: &Path,
    params: &ExactDedupeParams,
) -> Option<(NodeId, PathBuf, bool)> {
    let target_path = match params.scope_path.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => lexical_clean(Path::new(s)),
        _ => scan_root.to_path_buf(),
    };

    if is_path_excluded_by_dsm(&target_path, params.ignore_eadir, params.include_recycle) {
        return None;
    }

    let in_recycle_prefix = path_has_recycle_component(&target_path);

    if target_path == scan_root {
        let root_id = tree.root_id();
        if !tree.node(root_id).is_dir() {
            return None;
        }
        return Some((root_id, target_path, in_recycle_prefix));
    }

    let rel = target_path.strip_prefix(scan_root).ok()?;
    let mut cur_id = tree.root_id();
    let mut cur_path = scan_root.to_path_buf();
    let mut cur_recycle = in_recycle_prefix || tree.node(cur_id).is_recycle();

    for comp in rel.components() {
        let Component::Normal(os_name) = comp else {
            continue;
        };
        let target_bytes = os_str_bytes(os_name);
        let mut found = None;
        for &cid in tree.children(cur_id) {
            if tree.name_bytes(cid) == target_bytes.as_slice() {
                found = Some(cid);
                break;
            }
        }
        let cid = found?;
        let cnode = tree.node(cid);
        if !cnode.is_dir() {
            return None;
        }
        cur_path.push(os_name);
        if is_excluded_dsm_dir(
            tree.name_bytes(cid),
            &cur_path,
            params.ignore_eadir,
            params.include_recycle,
        ) {
            return None;
        }
        cur_recycle |= cnode.is_recycle() || tree.name_bytes(cid) == b"#recycle";
        cur_id = cid;
    }

    Some((cur_id, cur_path, cur_recycle))
}

fn collect_scope_tree(
    tree: &ScanTree,
    scope_id: NodeId,
    scope_path: &Path,
    initial_in_recycle: bool,
    params: &ExactDedupeParams,
) -> ScopeCollection {
    struct Frame {
        id: NodeId,
        parent_dir: Option<NodeId>,
        path: PathBuf,
        in_recycle: bool,
        expanded: bool,
        excluded_non_eadir_child: bool,
    }

    let mut files = Vec::new();
    let mut file_idx_by_id = HashMap::new();
    let mut dirs: Vec<DirInfo> = Vec::new();
    let mut dir_idx_by_id: HashMap<NodeId, usize> = HashMap::new();

    let mut stack = vec![Frame {
        id: scope_id,
        parent_dir: None,
        path: scope_path.to_path_buf(),
        in_recycle: initial_in_recycle || tree.node(scope_id).is_recycle(),
        expanded: false,
        excluded_non_eadir_child: false,
    }];

    while let Some(mut frame) = stack.pop() {
        let node = tree.node(frame.id);
        if !node.is_dir() {
            continue;
        }

        if !frame.expanded {
            frame.expanded = true;
            let children = tree.children(frame.id);
            let mut subdirs = Vec::new();

            for &cid in children {
                let cnode = tree.node(cid);
                let cname_bytes = tree.name_bytes(cid);
                let mut cpath = frame.path.clone();
                push_name_bytes(&mut cpath, cname_bytes);

                if cnode.is_dir() {
                    if is_eadir_name(cname_bytes) && params.ignore_eadir {
                        // Indexing sidecar metadata (@eaDir / @syno_ea) is ignored cleanly
                        // without disqualifying the parent folder from whole-folder rollup.
                        continue;
                    }
                    if is_excluded_dsm_dir(
                        cname_bytes,
                        &cpath,
                        params.ignore_eadir,
                        params.include_recycle,
                    ) {
                        frame.excluded_non_eadir_child = true;
                        continue;
                    }
                    let c_recycle =
                        frame.in_recycle || cnode.is_recycle() || cname_bytes == b"#recycle";
                    subdirs.push(Frame {
                        id: cid,
                        parent_dir: Some(frame.id),
                        path: cpath,
                        in_recycle: c_recycle,
                        expanded: false,
                        excluded_non_eadir_child: false,
                    });
                } else {
                    if is_volume_root_at_entry(cname_bytes, &cpath) {
                        frame.excluded_non_eadir_child = true;
                        continue;
                    }
                    let idx = files.len();
                    file_idx_by_id.insert(cid, idx);
                    files.push(FileEntry {
                        node_id: cid,
                        parent_dir: Some(frame.id),
                        path: cpath,
                        name: tree.name_lossy(cid).into_owned(),
                        scan_size: cnode.size,
                        allocated: cnode.allocated,
                        scan_mtime_sec: cnode.mtime,
                        scan_mtime_nsec: cnode.mtime_nsec,
                        lstat_dev: tree.dev(cid).unwrap_or(0),
                        lstat_ino: cnode.ino,
                        in_recycle: frame.in_recycle,
                    });
                }
            }

            stack.push(frame);
            for sub in subdirs.into_iter().rev() {
                stack.push(sub);
            }
            continue;
        }

        // Post-order aggregation for Pass 4a.
        let mut eligible =
            !node.has_skipped_children() && !node.has_error() && !frame.excluded_non_eadir_child;
        let mut effective_size = 0u64;
        let mut effective_allocated = 0u64;
        let mut user_file_count = 0u64;
        let mut direct_files = Vec::new();
        let mut direct_dirs = Vec::new();

        enum EntryKind {
            File,
            Dir,
        }
        struct StructEntry<'a> {
            name: &'a [u8],
            kind: EntryKind,
            size: u64,
            dir_sig: [u8; 32],
        }
        let mut struct_entries: Vec<StructEntry<'_>> = Vec::new();

        for &cid in tree.children(frame.id) {
            let cnode = tree.node(cid);
            let cname_bytes = tree.name_bytes(cid);
            if cnode.is_dir() {
                if let Some(&child_dir_idx) = dir_idx_by_id.get(&cid) {
                    let cd = &dirs[child_dir_idx];
                    if !cd.eligible {
                        eligible = false;
                    }
                    effective_size = effective_size.saturating_add(cd.effective_size);
                    effective_allocated =
                        effective_allocated.saturating_add(cd.effective_allocated);
                    user_file_count = user_file_count.saturating_add(cd.user_file_count);
                    direct_dirs.push(cid);
                    struct_entries.push(StructEntry {
                        name: cname_bytes,
                        kind: EntryKind::Dir,
                        size: cd.effective_size,
                        dir_sig: cd.structural_sig,
                    });
                }
            } else if file_idx_by_id.contains_key(&cid) {
                effective_size = effective_size.saturating_add(cnode.size);
                effective_allocated = effective_allocated.saturating_add(cnode.allocated);
                user_file_count = user_file_count.saturating_add(1);
                direct_files.push(cid);
                struct_entries.push(StructEntry {
                    name: cname_bytes,
                    kind: EntryKind::File,
                    size: cnode.size,
                    dir_sig: [0u8; 32],
                });
            }
        }

        struct_entries.sort_by(|a, b| a.name.cmp(b.name));
        let mut hasher = blake3::Hasher::new();
        for se in struct_entries {
            hasher.update(&(se.name.len() as u32).to_le_bytes());
            hasher.update(se.name);
            match se.kind {
                EntryKind::File => {
                    hasher.update(&[0u8]);
                    hasher.update(&se.size.to_le_bytes());
                }
                EntryKind::Dir => {
                    hasher.update(&[1u8]);
                    hasher.update(&se.size.to_le_bytes());
                    hasher.update(&se.dir_sig);
                }
            }
        }
        let structural_sig = *hasher.finalize().as_bytes();

        let dir_idx = dirs.len();
        dir_idx_by_id.insert(frame.id, dir_idx);
        dirs.push(DirInfo {
            node_id: frame.id,
            parent_dir: frame.parent_dir,
            path: frame.path,
            name: tree.name_lossy(frame.id).into_owned(),
            mtime: node.mtime,
            dev: tree.dev(frame.id).unwrap_or(0),
            ino: node.ino,
            in_recycle: frame.in_recycle,
            eligible,
            effective_size,
            effective_allocated,
            user_file_count,
            structural_sig,
            direct_files,
            direct_dirs,
        });
    }

    ScopeCollection {
        files,
        file_idx_by_id,
        dirs,
        dir_idx_by_id,
    }
}

fn collect_subtree_dir_indices(
    roots: &HashSet<usize>,
    dirs: &[DirInfo],
    dir_idx_by_id: &HashMap<NodeId, usize>,
) -> HashSet<usize> {
    let mut visited = HashSet::new();
    let mut stack: Vec<usize> = roots.iter().copied().collect();
    while let Some(idx) = stack.pop() {
        if !visited.insert(idx) {
            continue;
        }
        for &cid in &dirs[idx].direct_dirs {
            if let Some(&c_idx) = dir_idx_by_id.get(&cid) {
                stack.push(c_idx);
            }
        }
    }
    visited
}

fn compute_dir_content_hash(
    d: &DirInfo,
    files: &[FileEntry],
    file_idx_by_id: &HashMap<NodeId, usize>,
    dirs: &[DirInfo],
    dir_idx_by_id: &HashMap<NodeId, usize>,
    file_digests: &HashMap<NodeId, String>,
    dir_content_hashes: &HashMap<NodeId, [u8; 32]>,
) -> Option<[u8; 32]> {
    enum ContentEntry<'a> {
        File {
            name: &'a [u8],
            digest: &'a str,
            size: u64,
        },
        Dir {
            name: &'a [u8],
            hash: [u8; 32],
            size: u64,
        },
    }

    let mut entries = Vec::with_capacity(d.direct_files.len() + d.direct_dirs.len());
    for &fid in &d.direct_files {
        let digest = file_digests.get(&fid)?;
        let f = &files[file_idx_by_id[&fid]];
        entries.push(ContentEntry::File {
            name: f.name.as_bytes(),
            digest: digest.as_str(),
            size: f.scan_size,
        });
    }
    for &cid in &d.direct_dirs {
        let c_idx = dir_idx_by_id[&cid];
        let cd = &dirs[c_idx];
        if !cd.eligible {
            return None;
        }
        let &chash = dir_content_hashes.get(&cid)?;
        entries.push(ContentEntry::Dir {
            name: cd.name.as_bytes(),
            hash: chash,
            size: cd.effective_size,
        });
    }

    entries.sort_by(|a, b| {
        let na = match a {
            ContentEntry::File { name, .. } | ContentEntry::Dir { name, .. } => *name,
        };
        let nb = match b {
            ContentEntry::File { name, .. } | ContentEntry::Dir { name, .. } => *name,
        };
        na.cmp(nb)
    });

    let mut hasher = blake3::Hasher::new();
    for e in entries {
        match e {
            ContentEntry::File { name, digest, size } => {
                hasher.update(&(name.len() as u32).to_le_bytes());
                hasher.update(name);
                hasher.update(&[0u8]);
                hasher.update(&(digest.len() as u32).to_le_bytes());
                hasher.update(digest.as_bytes());
                hasher.update(&size.to_le_bytes());
            }
            ContentEntry::Dir { name, hash, size } => {
                hasher.update(&(name.len() as u32).to_le_bytes());
                hasher.update(name);
                hasher.update(&[1u8]);
                hasher.update(&hash);
                hasher.update(&size.to_le_bytes());
            }
        }
    }
    Some(*hasher.finalize().as_bytes())
}

fn collect_dir_relative_files(
    dir_idx: usize,
    prefix: &str,
    dirs: &[DirInfo],
    dir_idx_by_id: &HashMap<NodeId, usize>,
    files: &[FileEntry],
    file_idx_by_id: &HashMap<NodeId, usize>,
    out: &mut Vec<(String, NodeId)>,
) {
    let d = &dirs[dir_idx];
    for &fid in &d.direct_files {
        let f = &files[file_idx_by_id[&fid]];
        let rel = if prefix.is_empty() {
            f.name.clone()
        } else {
            format!("{prefix}/{}", f.name)
        };
        out.push((rel, fid));
    }
    for &cid in &d.direct_dirs {
        let c_idx = dir_idx_by_id[&cid];
        let cd = &dirs[c_idx];
        let sub_prefix = if prefix.is_empty() {
            cd.name.clone()
        } else {
            format!("{prefix}/{}", cd.name)
        };
        collect_dir_relative_files(
            c_idx,
            &sub_prefix,
            dirs,
            dir_idx_by_id,
            files,
            file_idx_by_id,
            out,
        );
    }
}

fn mark_dir_chain_ineligible(
    mut dir_id: Option<NodeId>,
    dirs: &mut [DirInfo],
    dir_idx_by_id: &HashMap<NodeId, usize>,
) {
    while let Some(id) = dir_id {
        let Some(&idx) = dir_idx_by_id.get(&id) else {
            break;
        };
        if !dirs[idx].eligible {
            break;
        }
        dirs[idx].eligible = false;
        dir_id = dirs[idx].parent_dir;
    }
}

pub(crate) fn verify_file_lstat(entry: &mut FileEntry) -> bool {
    let Ok(meta) = fs::symlink_metadata(&entry.path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    if meta.len() != entry.scan_size {
        return false;
    }
    let (sec, nsec) = meta_mtime(&meta);
    if sec != entry.scan_mtime_sec || nsec != entry.scan_mtime_nsec {
        return false;
    }
    entry.lstat_dev = meta_dev(&meta);
    entry.lstat_ino = meta_ino(&meta);
    true
}

pub(crate) fn fstat_matches(f: &File, expected: &ExpectedFileMeta) -> bool {
    let Ok(meta) = f.metadata() else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() != expected.size {
        return false;
    }
    let (sec, nsec) = meta_mtime(&meta);
    sec == expected.mtime_sec && nsec == expected.mtime_nsec
}

pub(crate) fn partial_hash_file(
    item: &ScheduledFile,
    expected: &ExpectedFileMeta,
    cancel: &AtomicBool,
    buf: &mut [u8],
) -> Result<u128, ReadFailure> {
    if cancel.load(Ordering::Acquire) {
        return Err(ReadFailure::Cancelled);
    }
    let mut f = File::open(&item.path).map_err(|_| ReadFailure::IoError)?;
    if !fstat_matches(&f, expected) {
        return Err(ReadFailure::Mutated);
    }

    let head_len = (expected.size as usize).min(PARTIAL_CHUNK_BYTES);
    let mut hasher = xxhash_rust::xxh3::Xxh3::new();
    if head_len > 0 {
        f.read_exact(&mut buf[..head_len])
            .map_err(|_| ReadFailure::Mutated)?;
        hasher.update(&buf[..head_len]);
    }

    if expected.size > PARTIAL_CHUNK_BYTES as u64 {
        let tail_len =
            ((expected.size - PARTIAL_CHUNK_BYTES as u64) as usize).min(PARTIAL_CHUNK_BYTES);
        let tail_offset = expected.size - tail_len as u64;
        f.seek(SeekFrom::Start(tail_offset))
            .map_err(|_| ReadFailure::Mutated)?;
        f.read_exact(&mut buf[..tail_len])
            .map_err(|_| ReadFailure::Mutated)?;
        hasher.update(&buf[..tail_len]);
    }

    if !fstat_matches(&f, expected) {
        return Err(ReadFailure::Mutated);
    }
    Ok(hasher.digest128())
}

pub(crate) fn full_hash_file(
    item: &ScheduledFile,
    expected: &ExpectedFileMeta,
    algo: HashAlgo,
    cancel: &AtomicBool,
    buf: &mut [u8],
) -> Result<String, ReadFailure> {
    if cancel.load(Ordering::Acquire) {
        return Err(ReadFailure::Cancelled);
    }
    let mut f = File::open(&item.path).map_err(|_| ReadFailure::IoError)?;
    if !fstat_matches(&f, expected) {
        return Err(ReadFailure::Mutated);
    }

    if expected.size == 0 {
        if !fstat_matches(&f, expected) {
            return Err(ReadFailure::Mutated);
        }
        return Ok(empty_digest_for_algo(algo));
    }

    enum StreamHasher {
        Blake3(Box<blake3::Hasher>),
        Xxh3(Box<xxhash_rust::xxh3::Xxh3>),
        Sha256(Box<sha2::Sha256>),
    }

    impl StreamHasher {
        fn new(algo: HashAlgo) -> Self {
            match algo {
                HashAlgo::Blake3 => Self::Blake3(Box::new(blake3::Hasher::new())),
                HashAlgo::Xxh3 => Self::Xxh3(Box::new(xxhash_rust::xxh3::Xxh3::new())),
                HashAlgo::Sha256 => Self::Sha256(Box::new(sha2::Sha256::new())),
            }
        }

        fn update(&mut self, data: &[u8]) {
            match self {
                Self::Blake3(h) => {
                    h.update(data);
                }
                Self::Xxh3(h) => h.update(data),
                Self::Sha256(h) => h.update(data),
            }
        }

        fn finalize_hex(self) -> String {
            match self {
                Self::Blake3(h) => h.finalize().to_hex().to_string(),
                Self::Xxh3(h) => format!("{:032x}", h.digest128()),
                Self::Sha256(h) => {
                    let bytes = h.finalize();
                    let mut out = String::with_capacity(64);
                    for b in bytes {
                        out.push_str(&format!("{b:02x}"));
                    }
                    out
                }
            }
        }
    }

    let mut hasher = StreamHasher::new(algo);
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

    Ok(hasher.finalize_hex())
}

fn empty_digest_for_algo(algo: HashAlgo) -> String {
    match algo {
        HashAlgo::Blake3 => blake3::hash(&[]).to_hex().to_string(),
        HashAlgo::Xxh3 => format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&[])),
        HashAlgo::Sha256 => {
            let bytes = sha2::Sha256::digest([]);
            let mut out = String::with_capacity(64);
            for b in bytes {
                out.push_str(&format!("{b:02x}"));
            }
            out
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn lookup_cached_digest(
    path: &Path,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: u32,
    algo: HashAlgo,
    xattr_cache: bool,
    db: Option<&Database>,
    pending_db_rows: &mut Vec<CachedHashRow>,
) -> Option<String> {
    if let Some(database) = db
        && let Ok(Some(digest)) = database.get_cached_hash(
            &path.to_string_lossy(),
            size,
            mtime_sec,
            mtime_nsec,
            algo.as_str(),
        )
    {
        return Some(digest);
    }

    if xattr_cache
        && algo == HashAlgo::Blake3
        && let Ok(Some(raw)) = xattr::get(path, XATTR_BLAKE3_KEY)
        && let Some(digest) = parse_xattr_blake3(&raw, size, mtime_sec, mtime_nsec)
    {
        if db.is_some() {
            pending_db_rows.push(CachedHashRow {
                path: path.to_string_lossy().into_owned(),
                size,
                mtime_sec,
                mtime_nsec,
                algo: algo.as_str().to_string(),
                digest: digest.clone(),
            });
            if pending_db_rows.len() >= DB_BATCH_SIZE {
                flush_db_cache(db, pending_db_rows);
            }
        }
        return Some(digest);
    }

    None
}

fn parse_xattr_blake3(
    raw: &[u8],
    expected_size: u64,
    expected_sec: i64,
    expected_nsec: u32,
) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    let mut parts = text.split(':');
    let version = parts.next()?;
    let size_str = parts.next()?;
    let sec_str = parts.next()?;
    let nsec_str = parts.next()?;
    let hex = parts.next()?;
    if parts.next().is_some() || version != "v1" {
        return None;
    }
    if size_str.parse::<u64>().ok()? != expected_size {
        return None;
    }
    if sec_str.parse::<i64>().ok()? != expected_sec {
        return None;
    }
    if nsec_str.parse::<u32>().ok()? != expected_nsec {
        return None;
    }
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(hex.to_ascii_lowercase())
}

fn write_xattr_digest(path: &Path, size: u64, mtime_sec: i64, mtime_nsec: u32, digest: &str) {
    let val = format!("v1:{size}:{mtime_sec}:{mtime_nsec}:{digest}");
    let _ = xattr::set(path, XATTR_BLAKE3_KEY, val.as_bytes());
}

pub(crate) fn flush_db_cache(db: Option<&Database>, pending: &mut Vec<CachedHashRow>) {
    if pending.is_empty() {
        return;
    }
    if let Some(database) = db {
        let _ = database.put_cached_hashes(pending);
    }
    pending.clear();
}

pub(crate) fn inspect_cached_extent(
    platform: &dyn PlatformOps,
    cache: &mut HashMap<PathBuf, ExtentSummary>,
    path: &Path,
    size: u64,
) -> ExtentSummary {
    if let Some(existing) = cache.get(path) {
        return existing.clone();
    }
    let summary = platform
        .inspect_extents(path, size)
        .unwrap_or(ExtentSummary {
            first_lba: 0,
            physical_non_shared: size,
            shared_bytes: 0,
            extent_digest: None,
        });
    cache.insert(path.to_path_buf(), summary.clone());
    summary
}

pub(crate) fn compare_file_preference(a: &FileEntry, b: &FileEntry) -> std::cmp::Ordering {
    a.in_recycle
        .cmp(&b.in_recycle)
        .then_with(|| a.scan_mtime_sec.cmp(&b.scan_mtime_sec))
        .then_with(|| {
            a.path
                .components()
                .count()
                .cmp(&b.path.components().count())
        })
        .then_with(|| a.name.len().cmp(&b.name.len()))
        .then_with(|| a.path.cmp(&b.path))
}

fn compare_dir_preference(a: &DirInfo, b: &DirInfo) -> std::cmp::Ordering {
    a.in_recycle
        .cmp(&b.in_recycle)
        .then_with(|| a.mtime.cmp(&b.mtime))
        .then_with(|| {
            a.path
                .components()
                .count()
                .cmp(&b.path.components().count())
        })
        .then_with(|| a.name.len().cmp(&b.name.len()))
        .then_with(|| a.path.cmp(&b.path))
}

fn is_eadir_name(name: &[u8]) -> bool {
    name == b"@eaDir" || name == b"@syno_ea"
}

fn is_dsm_always_excluded_name(name: &[u8]) -> bool {
    matches!(
        name,
        b"#snapshot"
            | b"@sharesnap"
            | b"@docker"
            | b"@synologydrive"
            | b"@appstore"
            | b"@appdata"
            | b"@database"
            | b"@ActiveBackup"
            | b"@iSCSI"
    )
}

fn is_volume_dir_name(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(b"volume") else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    if rest.iter().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(r) = rest
        .strip_prefix(b"USB")
        .or_else(|| rest.strip_prefix(b"SATA"))
    {
        return !r.is_empty() && r.iter().all(|b| b.is_ascii_digit());
    }
    false
}

fn is_volume_root_at_entry(name: &[u8], full_path: &Path) -> bool {
    if name.starts_with(b"@")
        && let Some(parent) = full_path.parent()
        && let Some(parent_name) = parent.file_name()
        && is_volume_dir_name(&os_str_bytes(parent_name))
    {
        return true;
    }
    has_root_volume_at_prefix(full_path)
}

fn is_excluded_dsm_dir(
    dir_name: &[u8],
    full_path: &Path,
    ignore_eadir: bool,
    include_recycle: bool,
) -> bool {
    if is_dsm_always_excluded_name(dir_name) {
        return true;
    }
    if ignore_eadir && is_eadir_name(dir_name) {
        return true;
    }
    if !include_recycle && dir_name == b"#recycle" {
        return true;
    }
    is_volume_root_at_entry(dir_name, full_path)
}

fn has_root_volume_at_prefix(path: &Path) -> bool {
    let mut comps = path.components();
    if !matches!(comps.next(), Some(Component::RootDir)) {
        return false;
    }
    let Some(Component::Normal(vol)) = comps.next() else {
        return false;
    };
    let Some(Component::Normal(child)) = comps.next() else {
        return false;
    };
    os_str_bytes(vol).starts_with(b"volume") && os_str_bytes(child).starts_with(b"@")
}

fn is_path_excluded_by_dsm(path: &Path, ignore_eadir: bool, include_recycle: bool) -> bool {
    if has_root_volume_at_prefix(path) {
        return true;
    }
    for anc in path.ancestors() {
        let Some(name) = anc.file_name() else {
            continue;
        };
        let bytes = os_str_bytes(name);
        if is_excluded_dsm_dir(&bytes, anc, ignore_eadir, include_recycle) {
            return true;
        }
    }
    false
}

fn path_has_recycle_component(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(n) if os_str_bytes(n) == b"#recycle"))
}

fn push_name_bytes(path: &mut PathBuf, name: &[u8]) {
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        path.push(OsStr::from_bytes(name));
    }
    #[cfg(not(unix))]
    {
        path.push(String::from_utf8_lossy(name).as_ref());
    }
}

fn os_str_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().as_bytes().to_vec()
    }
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
pub(crate) fn meta_mtime(meta: &fs::Metadata) -> (i64, u32) {
    use std::os::unix::fs::MetadataExt;
    (meta.mtime(), meta.mtime_nsec().clamp(0, 999_999_999) as u32)
}

#[cfg(not(unix))]
pub(crate) fn meta_mtime(meta: &fs::Metadata) -> (i64, u32) {
    use std::time::UNIX_EPOCH;
    let secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (secs, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ScanOptions;
    use crate::platform::{ExtentSummary, MockPlatform};
    use crate::scanner::Scanner;
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    #[cfg(unix)]
    fn file_dev(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).unwrap().dev()
    }

    #[cfg(not(unix))]
    fn file_dev(_path: &Path) -> u64 {
        0
    }

    fn write_bytes(path: &Path, data: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
    }

    fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| seed.wrapping_add((i % 251) as u8))
            .collect()
    }

    fn scan_dir(root: &Path, platform: Arc<dyn PlatformOps>) -> ScanSnapshot {
        let scanner = Scanner::new(platform);
        scanner
            .scan_path(
                root,
                ScanOptions {
                    skip_snapshots: false,
                    scan_dsm_internals: true,
                    ..Default::default()
                },
            )
            .unwrap()
    }

    #[test]
    fn excludes_dsm_system_dirs_snapshots_and_recycle_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let payload = deterministic_bytes(80 * 1024, 17);

        let vol1 = dir.path().join("volume1");
        write_bytes(&vol1.join("@docker/overlay2/layer.bin"), &payload);
        write_bytes(&vol1.join("@synologydrive/chunk.bin"), &payload);
        write_bytes(&vol1.join("@appstore/pkg.bin"), &payload);
        write_bytes(&vol1.join("share/#snapshot/snap1/dup.bin"), &payload);
        write_bytes(&vol1.join("share/@sharesnap/snap2/dup.bin"), &payload);
        write_bytes(&vol1.join("share/@eaDir/dup.bin"), &payload);
        write_bytes(&vol1.join("share/#recycle/dup.bin"), &payload);
        write_bytes(&vol1.join("share/live1.bin"), &payload);
        write_bytes(&vol1.join("share/sub/live2.bin"), &payload);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);
        let events = Mutex::new(Vec::new());

        let report = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams::default(),
            None,
            platform.as_ref(),
            |p| events.lock().unwrap().push(p),
        )
        .unwrap();

        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.file_groups_count, 1);
        assert_eq!(report.folder_groups_count, 0);
        assert_eq!(report.groups[0].items.len(), 2);
        for item in &report.groups[0].items {
            assert!(!item.path.contains("@docker"));
            assert!(!item.path.contains("@synologydrive"));
            assert!(!item.path.contains("@appstore"));
            assert!(!item.path.contains("#snapshot"));
            assert!(!item.path.contains("@sharesnap"));
            assert!(!item.path.contains("@eaDir"));
            assert!(!item.path.contains("#recycle"));
            assert!(!item.in_recycle);
        }
        assert!(report.groups[0].items.iter().any(|i| i.is_keeper));

        let last = events.lock().unwrap().last().cloned().unwrap();
        assert!(!last.active);
        assert!(last.error.is_empty());

        let with_recycle = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                include_recycle: true,
                ..Default::default()
            },
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();
        assert_eq!(with_recycle.groups.len(), 1);
        assert_eq!(with_recycle.groups[0].items.len(), 3);
        let recycled: Vec<_> = with_recycle.groups[0]
            .items
            .iter()
            .filter(|i| i.in_recycle)
            .collect();
        assert_eq!(recycled.len(), 1);
        assert!(recycled[0].path.contains("#recycle"));
    }

    #[test]
    fn collapses_hardlinks_and_ignores_zero_byte_files() {
        let dir = tempfile::tempdir().unwrap();
        let payload = deterministic_bytes(80 * 1024, 31);
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        write_bytes(&a, &payload);
        fs::hard_link(&a, &b).unwrap();
        write_bytes(&dir.path().join("empty1.txt"), &[]);
        write_bytes(&dir.path().join("empty2.txt"), &[]);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);

        let report = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                min_size: 0,
                ..Default::default()
            },
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.groups_count, 0);
        assert!(report.groups.is_empty());
    }

    #[test]
    fn tags_shared_extents_and_computes_physical_reclaimable_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let payload = deterministic_bytes(80 * 1024, 42);
        let p1 = dir.path().join("copy1.bin");
        let p2 = dir.path().join("copy2.bin");
        write_bytes(&p1, &payload);
        write_bytes(&p2, &payload);

        let dev = file_dev(&p1);
        let size = payload.len() as u64;
        let extent = ExtentSummary {
            first_lba: 1024,
            physical_non_shared: 0,
            shared_bytes: size,
            extent_digest: Some([0xAB; 16]),
        };
        let platform = Arc::new(
            MockPlatform::default()
                .with_extent(&p1, extent.clone())
                .with_extent(&p2, extent),
        );
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);

        let report = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                detect_shared_extents: true,
                ..Default::default()
            },
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.groups.len(), 1);
        let grp = &report.groups[0];
        assert!(grp.already_reflinked);
        assert_eq!(grp.reclaimable_bytes, size);
        assert_eq!(grp.physical_reclaimable_bytes, 0);
        assert!(grp.items.iter().all(|i| i.shared_extents));
        assert_eq!(dev, grp.items[0].dev);
    }

    #[test]
    fn skips_mid_hash_mutated_file_and_never_caches_it() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db = Database::new_unchecked_for_test(db_dir.path()).unwrap();

        let payload = deterministic_bytes(80 * 1024, 77);
        let p1 = dir.path().join("twin1.bin");
        let p2 = dir.path().join("twin2.bin");
        write_bytes(&p1, &payload);
        write_bytes(&p2, &payload);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());
        let old_size = payload.len() as u64;
        let p2_meta = fs::metadata(&p2).unwrap();
        #[cfg(unix)]
        let (old_sec, old_nsec) = {
            use std::os::unix::fs::MetadataExt;
            (p2_meta.mtime(), p2_meta.mtime_nsec() as u32)
        };
        #[cfg(not(unix))]
        let (old_sec, old_nsec) = (0i64, 0u32);

        // Mutate twin2 after scan_path but before find_exact_duplicates.
        {
            let mut f = OpenOptions::new().append(true).open(&p2).unwrap();
            f.write_all(b"MUTATED_AFTER_SCAN").unwrap();
        }

        let cancel = AtomicBool::new(false);
        let report = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                xattr_cache: true,
                ..Default::default()
            },
            Some(&db),
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.groups_count, 0);
        assert_eq!(
            db.get_cached_hash(
                &p2.to_string_lossy(),
                old_size,
                old_sec,
                old_nsec,
                HashAlgo::Blake3.as_str(),
            )
            .unwrap(),
            None
        );
        let xattr_val = xattr::get(&p2, "user.syndirstat.blake3").ok().flatten();
        assert!(xattr_val.is_none());
    }

    #[test]
    fn xattr_cache_hits_and_misses_when_supported() {
        let dir = tempfile::tempdir().unwrap();
        let probe = dir.path().join("probe.bin");
        write_bytes(&probe, b"probe");
        if let Err(err) = xattr::set(&probe, "user.syndirstat.test", b"ok")
            && err.raw_os_error().is_some_and(|code| {
                code == libc::ENOTSUP
                    || code == libc::EOPNOTSUPP
                    || code == libc::EROFS
                    || code == libc::EACCES
            })
        {
            return;
        }
        let _ = fs::remove_file(&probe);

        let payload = deterministic_bytes(80 * 1024, 91);
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        write_bytes(&a, &payload);
        write_bytes(&b, &payload);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);

        let r1 = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                xattr_cache: true,
                ..Default::default()
            },
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();
        assert_eq!(r1.groups.len(), 1);
        assert!(r1.files_hashed >= 2);

        let raw = xattr::get(&a, "user.syndirstat.blake3")
            .unwrap()
            .expect("xattr written on run 1");
        let text = String::from_utf8(raw).unwrap();
        assert!(text.starts_with("v1:"));

        // Second run with no SQLite DB should hit xattr cache with zero file reads.
        let r2 = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                xattr_cache: true,
                ..Default::default()
            },
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();
        assert_eq!(r2.groups.len(), 1);
        assert_eq!(r2.files_hashed, 0);
        assert_eq!(r2.groups[0].hash, r1.groups[0].hash);

        // Corrupt / stale xattr must miss and re-hash.
        xattr::set(&a, "user.syndirstat.blake3", b"v1:1:0:0:deadbeef").unwrap();
        let r3 = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                xattr_cache: true,
                ..Default::default()
            },
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();
        assert_eq!(r3.groups.len(), 1);
        assert!(r3.files_hashed >= 1);
    }

    #[test]
    fn sidecar_safe_whole_folder_rollup_rolls_up_identical_and_rejects_mismatched_sidecar() {
        let track = deterministic_bytes(128 * 1024, 5);
        let mut info_a = vec![b'A'; 500];
        info_a[0..5].copy_from_slice(b"ALB_A");
        let mut info_c = vec![b'A'; 500];
        info_c[0..5].copy_from_slice(b"ALB_C");

        // Case 1: albumA (with @eaDir) and albumB match byte-for-byte -> Folder group, no loose File group.
        let dir1 = tempfile::tempdir().unwrap();
        write_bytes(&dir1.path().join("albumA/track.flac"), &track);
        write_bytes(&dir1.path().join("albumA/info.nfo"), &info_a);
        write_bytes(
            &dir1.path().join("albumA/@eaDir/thumb.jpg"),
            &deterministic_bytes(4096, 99),
        );
        write_bytes(&dir1.path().join("albumB/track.flac"), &track);
        write_bytes(&dir1.path().join("albumB/info.nfo"), &info_a);

        let platform = Arc::new(MockPlatform::default());
        let snap1 = scan_dir(dir1.path(), platform.clone());
        let cancel = AtomicBool::new(false);
        let rep1 = find_exact_duplicates(
            &cancel,
            &snap1,
            &ExactDedupeParams::default(),
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        assert_eq!(rep1.folder_groups_count, 1);
        assert_eq!(rep1.file_groups_count, 0);
        assert_eq!(rep1.groups.len(), 1);
        assert_eq!(rep1.groups[0].kind, DedupeGroupKind::Folder);
        assert_eq!(rep1.groups[0].size, (128 * 1024 + 500) as u64);

        // Case 2: albumA and albumC share track.flac (128 KiB) but have different 500 B info.nfo
        // -> must NOT roll up as folder; emits track.flac as a loose File group!
        let dir2 = tempfile::tempdir().unwrap();
        write_bytes(&dir2.path().join("albumA/track.flac"), &track);
        write_bytes(&dir2.path().join("albumA/info.nfo"), &info_a);
        write_bytes(&dir2.path().join("albumC/track.flac"), &track);
        write_bytes(&dir2.path().join("albumC/info.nfo"), &info_c);

        let snap2 = scan_dir(dir2.path(), platform.clone());
        let rep2 = find_exact_duplicates(
            &cancel,
            &snap2,
            &ExactDedupeParams::default(),
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        assert_eq!(rep2.folder_groups_count, 0);
        assert_eq!(rep2.file_groups_count, 1);
        assert_eq!(rep2.groups.len(), 1);
        assert_eq!(rep2.groups[0].kind, DedupeGroupKind::File);
        assert_eq!(rep2.groups[0].size, (128 * 1024) as u64);
    }

    #[test]
    fn prunes_nested_equal_cardinality_child_folder_groups_and_respects_scope() {
        let dir = tempfile::tempdir().unwrap();
        let big = deterministic_bytes(90 * 1024, 13);
        let note = b"readme sidecar".to_vec();

        // Two identical nested trees under root/lib1 and root/lib2, plus an out-of-scope file.
        write_bytes(&dir.path().join("lib1/nested/movie.mkv"), &big);
        write_bytes(&dir.path().join("lib1/nested/notes.txt"), &note);
        write_bytes(&dir.path().join("lib1/nested/empty.flag"), &[]);
        write_bytes(&dir.path().join("lib2/nested/movie.mkv"), &big);
        write_bytes(&dir.path().join("lib2/nested/notes.txt"), &note);
        write_bytes(&dir.path().join("lib2/nested/empty.flag"), &[]);
        write_bytes(&dir.path().join("outside/other.mkv"), &big);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);

        let full = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams::default(),
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();
        // Only the maximal parent folders [lib1, lib2] are emitted (lib1/nested & lib2/nested pruned).
        assert_eq!(full.folder_groups_count, 1);
        assert_eq!(full.file_groups_count, 0);
        assert_eq!(full.groups[0].items.len(), 2);
        assert!(
            full.groups[0]
                .items
                .iter()
                .all(|i| i.name == "lib1" || i.name == "lib2")
        );

        // Scoped to lib1/nested: only 1 copy inside scope -> 0 groups.
        let scoped = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                scope_path: Some(
                    dir.path()
                        .join("lib1/nested")
                        .to_string_lossy()
                        .into_owned(),
                ),
                ..Default::default()
            },
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();
        assert_eq!(scoped.groups_count, 0);
    }

    #[test]
    fn mutated_zero_byte_sidecar_disqualifies_candidate_folder_from_rollup() {
        let dir = tempfile::tempdir().unwrap();
        let big = deterministic_bytes(80 * 1024, 21);

        write_bytes(&dir.path().join("a/main.bin"), &big);
        write_bytes(&dir.path().join("a/marker.txt"), &[]);
        write_bytes(&dir.path().join("b/main.bin"), &big);
        write_bytes(&dir.path().join("b/marker.txt"), &[]);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());

        // Mutate 0-byte marker.txt in b/ after scan.
        write_bytes(&dir.path().join("b/marker.txt"), b"changed");

        let cancel = AtomicBool::new(false);
        let report = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams::default(),
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.folder_groups_count, 0);
        assert_eq!(report.file_groups_count, 1);
        assert_eq!(report.groups[0].kind, DedupeGroupKind::File);
    }

    #[test]
    fn sqlite_cache_works_across_xxh3_and_sha256_and_partial_hit_buckets() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db = Database::new_unchecked_for_test(db_dir.path()).unwrap();

        let payload = deterministic_bytes(70 * 1024, 55);
        let a = dir.path().join("a.bin");
        let b = dir.path().join("b.bin");
        write_bytes(&a, &payload);
        write_bytes(&b, &payload);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);

        for algo in [HashAlgo::Xxh3, HashAlgo::Sha256] {
            let r1 = find_exact_duplicates(
                &cancel,
                &snap,
                &ExactDedupeParams {
                    hash_algo: algo,
                    xattr_cache: true,
                    ..Default::default()
                },
                Some(&db),
                platform.as_ref(),
                |_| {},
            )
            .unwrap();
            assert_eq!(r1.groups.len(), 1);
            assert_eq!(r1.files_hashed, 2);

            let r2 = find_exact_duplicates(
                &cancel,
                &snap,
                &ExactDedupeParams {
                    hash_algo: algo,
                    xattr_cache: true,
                    ..Default::default()
                },
                Some(&db),
                platform.as_ref(),
                |_| {},
            )
            .unwrap();
            assert_eq!(r2.groups.len(), 1);
            assert_eq!(r2.files_hashed, 0);
            assert_eq!(r2.groups[0].hash, r1.groups[0].hash);
        }
    }

    #[test]
    fn marks_non_block_aligned_reflinked_files_as_already_reflinked_when_shared_bytes_exceeds_size()
    {
        let dir = tempfile::tempdir().unwrap();
        let payload = deterministic_bytes(80 * 1024 + 123, 63);
        let p1 = dir.path().join("unaligned1.bin");
        let p2 = dir.path().join("unaligned2.bin");
        write_bytes(&p1, &payload);
        write_bytes(&p2, &payload);

        let size = payload.len() as u64;
        let block_aligned_shared = 84 * 1024;
        let extent = ExtentSummary {
            first_lba: 2048,
            physical_non_shared: 0,
            shared_bytes: block_aligned_shared,
            extent_digest: Some([0xCD; 16]),
        };
        let platform = Arc::new(
            MockPlatform::default()
                .with_extent(&p1, extent.clone())
                .with_extent(&p2, extent),
        );
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);

        let report = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams {
                detect_shared_extents: true,
                ..Default::default()
            },
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        assert_eq!(report.groups.len(), 1);
        let grp = &report.groups[0];
        assert_eq!(grp.kind, DedupeGroupKind::File);
        assert!(grp.already_reflinked);
        assert_eq!(grp.reclaimable_bytes, size);
        assert_eq!(grp.physical_reclaimable_bytes, 0);
        assert!(grp.items.iter().all(|i| i.shared_extents));
    }

    #[test]
    fn excludes_non_directory_volume_at_files_from_dedupe_and_rollup() {
        let dir = tempfile::tempdir().unwrap();
        let payload = deterministic_bytes(80 * 1024, 88);

        // Regular `@*` files directly under `volume*` must be hard-excluded from loose File
        // groups AND disqualify their containing volume directory from Folder rollup.
        let copy_a = dir.path().join("copyA/volume1");
        let copy_b = dir.path().join("copyB/volume1");
        write_bytes(&copy_a.join("@syno_marker"), &payload);
        write_bytes(&copy_a.join("share/live.bin"), &payload);
        write_bytes(&copy_b.join("@syno_marker"), &payload);
        write_bytes(&copy_b.join("share/live.bin"), &payload);

        // Also include an unrelated `@normal_file` inside a user folder to ensure only
        // `/volume*/@*` entries are excluded.
        write_bytes(&copy_a.join("share/@user_file.bin"), &payload);
        write_bytes(&copy_b.join("share/@user_file.bin"), &payload);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);

        let report = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams::default(),
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        // `copyA/volume1` and `copyB/volume1` must NOT roll up as a Folder group (they contain
        // excluded `/volume1/@syno_marker`), while `copyA/volume1/share` and `copyB/volume1/share`
        // roll up cleanly without `@syno_marker`.
        for grp in &report.groups {
            for item in &grp.items {
                assert!(!item.path.contains("@syno_marker"));
                assert_ne!(item.name, "volume1");
            }
        }
        assert_eq!(report.folder_groups_count, 1);
        assert_eq!(report.file_groups_count, 0);
        assert!(report.groups[0].items.iter().all(|i| i.name == "share"));
    }

    #[test]
    fn nested_multi_cardinality_folder_groups_do_not_double_count_report_totals() {
        let dir = tempfile::tempdir().unwrap();
        let track = deterministic_bytes(80 * 1024, 31);
        let extra = deterministic_bytes(70 * 1024, 32);

        // 2-way parent group [volA, volB] (size = track + extra) and 3-way child group
        // [volA/album, volB/album, volC/album] (size = track).
        write_bytes(&dir.path().join("volA/album/track.flac"), &track);
        write_bytes(&dir.path().join("volA/extra.bin"), &extra);
        write_bytes(&dir.path().join("volB/album/track.flac"), &track);
        write_bytes(&dir.path().join("volB/extra.bin"), &extra);
        write_bytes(&dir.path().join("volC/album/track.flac"), &track);

        let platform = Arc::new(MockPlatform::default());
        let snap = scan_dir(dir.path(), platform.clone());
        let cancel = AtomicBool::new(false);

        let report = find_exact_duplicates(
            &cancel,
            &snap,
            &ExactDedupeParams::default(),
            None,
            platform.as_ref(),
            |_| {},
        )
        .unwrap();

        let parent_size = (track.len() + extra.len()) as u64;
        let child_size = track.len() as u64;

        assert_eq!(report.folder_groups_count, 2);
        assert_eq!(report.file_groups_count, 0);
        assert_eq!(report.reclaimable_bytes, parent_size + child_size);
        assert_eq!(report.physical_reclaimable_bytes, parent_size + child_size);
        assert_eq!(report.duplicate_files_count, 3);
    }
}

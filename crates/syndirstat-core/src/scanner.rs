use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

use crate::bloat::{BloatAccumulator, classify_bloat_dir, is_dsm_system_or_bloat_dir};
use crate::models::{
    AccessError, BloatCategory, ExtensionStat, ScanOptions, ScanProgress, ScanSnapshot,
    new_uuid_v4, now_rfc3339, now_unix_secs,
};
use crate::platform::PlatformOps;
use crate::tree::{
    ArenaNode, DirCounts, NodeId, ScanTree, ScanTreeBuilder, extract_extension, join_unix_path,
};
use crate::volumes::{extract_volume_root, get_volume_capacity, inspect_btrfs, lexical_clean};

const MAX_ACCESS_ERRORS: usize = 100;
const MAX_SNAPSHOT_BLOAT_FILES: usize = 250_000;
const MAX_SNAPSHOT_FIEMAP_CALLS: usize = 4_096;

#[derive(Debug)]
pub enum ScanError {
    PathNotFound(PathBuf),
    NotADirectory(PathBuf),
    AlreadyInProgress,
    Cancelled,
    Io(io::Error),
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PathNotFound(p) => write!(f, "target path does not exist: {}", p.display()),
            Self::NotADirectory(p) => write!(f, "target path is not a directory: {}", p.display()),
            Self::AlreadyInProgress => write!(f, "a scan is already in progress"),
            Self::Cancelled => write!(f, "scan cancelled by user"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
        }
    }
}

impl std::error::Error for ScanError {}

impl From<io::Error> for ScanError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Debug, Default)]
struct ScannerState {
    active: bool,
    start_time: Option<Instant>,
    elapsed_seconds: f64,
    last_error: String,
    latest_result: Option<ScanSnapshot>,
    estimated_bytes: u64,
    current_path: String,
    cancel_flag: Option<Arc<AtomicBool>>,
}

pub struct Scanner {
    platform: Arc<dyn PlatformOps>,
    state: Mutex<ScannerState>,
    scanned_files: AtomicU64,
    scanned_dirs: AtomicU64,
    scanned_bytes: AtomicU64,
    tx: broadcast::Sender<ScanProgress>,
}

impl Scanner {
    pub fn new(platform: Arc<dyn PlatformOps>) -> Self {
        let (tx, _) = broadcast::channel(64);
        Self {
            platform,
            state: Mutex::new(ScannerState::default()),
            scanned_files: AtomicU64::new(0),
            scanned_dirs: AtomicU64::new(0),
            scanned_bytes: AtomicU64::new(0),
            tx,
        }
    }

    pub fn is_active(&self) -> bool {
        self.state.lock().expect("scanner lock poisoned").active
    }

    pub fn cancel(&self) {
        let flag = {
            let guard = self.state.lock().expect("scanner lock poisoned");
            if guard.active {
                guard.cancel_flag.clone()
            } else {
                None
            }
        };
        if let Some(flag) = flag {
            flag.store(true, Ordering::Release);
        }
    }

    pub fn status(&self) -> ScanProgress {
        let guard = self.state.lock().expect("scanner lock poisoned");
        let elapsed = if guard.active {
            guard
                .start_time
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0)
        } else {
            guard.elapsed_seconds
        };
        let files = self.scanned_files.load(Ordering::Relaxed);
        let rate = if elapsed > 0.0 {
            (files as f64 / elapsed) as u64
        } else {
            0
        };
        let snapshot_id = guard
            .latest_result
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default();

        ScanProgress {
            active: guard.active,
            current_path: guard.current_path.clone(),
            scanned_files: files,
            scanned_dirs: self.scanned_dirs.load(Ordering::Relaxed),
            scanned_bytes: self.scanned_bytes.load(Ordering::Relaxed),
            elapsed_seconds: elapsed,
            scan_rate: rate,
            error: guard.last_error.clone(),
            has_result: guard.latest_result.is_some(),
            snapshot_id,
            estimated_bytes: guard.estimated_bytes,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ScanProgress> {
        self.tx.subscribe()
    }

    pub fn latest_result(&self) -> Option<ScanSnapshot> {
        self.state
            .lock()
            .expect("scanner lock poisoned")
            .latest_result
            .clone()
    }

    pub fn set_latest_result(&self, snap: ScanSnapshot) {
        {
            let mut guard = self.state.lock().expect("scanner lock poisoned");
            guard.latest_result = Some(snap);
        }
        let _ = self.tx.send(self.status());
    }

    pub fn cache_latest_result(&self, snap: ScanSnapshot) {
        let mut guard = self.state.lock().expect("scanner lock poisoned");
        if guard.latest_result.is_none() {
            guard.latest_result = Some(snap);
        }
    }

    pub fn forget_latest_if_id(&self, id: &str) {
        let mut guard = self.state.lock().expect("scanner lock poisoned");
        if guard.latest_result.as_ref().is_some_and(|s| s.id == id) {
            guard.latest_result = None;
        }
    }

    pub fn scan_path(&self, root: &Path, opts: ScanOptions) -> Result<ScanSnapshot, ScanError> {
        self.scan_path_with_hook(root, opts, |_| {})
    }

    pub fn scan_path_with_hook<F>(
        &self,
        root: &Path,
        opts: ScanOptions,
        on_complete: F,
    ) -> Result<ScanSnapshot, ScanError>
    where
        F: FnOnce(&mut ScanSnapshot),
    {
        let abs_path = clean_abs_path(root)?;
        let root_meta = match fs::metadata(&abs_path) {
            Ok(m) => m,
            Err(_) => return Err(ScanError::PathNotFound(abs_path)),
        };
        if !root_meta.is_dir() {
            return Err(ScanError::NotADirectory(abs_path));
        }

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let start_time = Instant::now();
        {
            let mut guard = self.state.lock().expect("scanner lock poisoned");
            if guard.active {
                return Err(ScanError::AlreadyInProgress);
            }
            guard.active = true;
            guard.start_time = Some(start_time);
            guard.elapsed_seconds = 0.0;
            guard.last_error.clear();
            guard.estimated_bytes = opts.estimated_bytes;
            guard.current_path = abs_path.to_string_lossy().into_owned();
            guard.cancel_flag = Some(Arc::clone(&cancel_flag));
        }
        self.scanned_files.store(0, Ordering::Relaxed);
        self.scanned_dirs.store(0, Ordering::Relaxed);
        self.scanned_bytes.store(0, Ordering::Relaxed);

        let mut active_guard = ActiveResetGuard {
            scanner: self,
            disarmed: false,
        };

        let root_dev = meta_dev(&root_meta);
        let root_ino = meta_ino(&root_meta);
        let (root_mtime, root_mtime_nsec) = meta_mtime(&root_meta);
        let mounts = self.platform.mount_points();
        let excluder = ExcludeMatcher::compile(&opts.exclude_patterns);

        let is_rotational = self
            .platform
            .pool_for_dev(root_dev, &abs_path)
            .is_rotational;
        let num_workers = if is_rotational {
            2
        } else {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(4, 8)
        };

        let mut worker_arenas: Vec<WorkerArena> =
            (0..num_workers).map(|_| WorkerArena::default()).collect();

        // Seed worker 0 node 0 with the root directory.
        let root_name_str = abs_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".to_string());
        let root_name_bytes = abs_path
            .file_name()
            .map(os_str_bytes)
            .unwrap_or_else(|| b"/".to_vec());
        let root_is_recycle = root_name_str == "#recycle";
        let root_is_syno_meta = root_name_str == "@eaDir" || root_name_str == "@syno_ea";
        let root_in_dsm = is_dsm_system_or_bloat_dir(&root_name_str);

        let root_off = worker_arenas[0].push_name(&root_name_bytes);
        worker_arenas[0].nodes.push(RawNode {
            parent_worker: u16::MAX,
            parent_local: u32::MAX,
            size: 0,
            allocated: 0,
            mtime: root_mtime,
            mtime_nsec: root_mtime_nsec,
            ino: root_ino,
            dev: root_dev,
            name_off: root_off.0,
            name_len: root_off.1,
            is_dir: true,
            is_recycle: root_is_recycle,
            is_syno_meta: root_is_syno_meta,
            has_skipped_children: false,
            has_error: false,
        });

        let work_queue = WorkQueue::new(WorkItem {
            path: abs_path.clone(),
            worker_id: 0,
            local_idx: 0,
            in_dsm_or_bloat: root_in_dsm,
        });

        let seen_inodes: [Mutex<HashSet<(u64, u64)>>; 16] =
            std::array::from_fn(|_| Mutex::new(HashSet::new()));
        let hardlink_saved_bytes = AtomicU64::new(0);
        let stale_cutoff = if opts.stale_access_days > 0 {
            Some(now_unix_secs().saturating_sub(i64::from(opts.stale_access_days) * 86_400))
        } else {
            None
        };

        let ticker_stop = TickerStop::new();
        let ctx = TraverseCtx {
            opts: &opts,
            root_dev,
            mounts: &mounts,
            excluder: &excluder,
            cancel_flag: &cancel_flag,
            seen_inodes: &seen_inodes,
            hardlink_saved_bytes: &hardlink_saved_bytes,
            stale_cutoff,
            scanner: self,
        };

        std::thread::scope(|scope| {
            let stop_ref = &ticker_stop;
            let cancel_ref = &cancel_flag;
            scope.spawn(move || {
                while !stop_ref.wait_timeout(Duration::from_millis(100)) {
                    if cancel_ref.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = self.tx.send(self.status());
                }
            });

            let mut handles = Vec::with_capacity(num_workers);
            for (worker_idx, arena) in worker_arenas.iter_mut().enumerate() {
                let q = &work_queue;
                let c = &ctx;
                handles.push(scope.spawn(move || {
                    run_worker(worker_idx as u16, arena, q, c);
                }));
            }
            for h in handles {
                let _ = h.join();
            }
            ticker_stop.signal();
        });

        if cancel_flag.load(Ordering::Acquire) {
            active_guard.disarm();
            self.finish_failed(ScanError::Cancelled.to_string());
            return Err(ScanError::Cancelled);
        }

        self.set_current_path("Saving snapshot");

        let mut stale_bytes = 0u64;
        let mut stale_files = 0u64;
        let mut snapshot_bloat_roots = Vec::new();
        for arena in &mut worker_arenas {
            stale_bytes = stale_bytes.saturating_add(arena.stale_bytes);
            stale_files = stale_files.saturating_add(arena.stale_files);
            snapshot_bloat_roots.append(&mut arena.snapshot_roots);
        }

        let (mut tree, inaccessible_dirs, access_errors) = merge_worker_arenas(worker_arenas);

        let root_path_str = abs_path.to_string_lossy().into_owned();
        let (ext_stats, mut bloat_acc, recycle_bytes, syno_meta_bytes) =
            aggregate_and_sort(&mut tree, &root_path_str, opts.scan_dsm_internals);

        if opts.skip_snapshots && opts.scan_dsm_internals && !snapshot_bloat_roots.is_empty() {
            collect_snapshot_bloat(
                &snapshot_bloat_roots,
                self.platform.as_ref(),
                &opts,
                &mounts,
                root_dev,
                &cancel_flag,
                &mut bloat_acc,
            );
            if cancel_flag.load(Ordering::Acquire) {
                active_guard.disarm();
                self.finish_failed(ScanError::Cancelled.to_string());
                return Err(ScanError::Cancelled);
            }
        }

        let bloat_report = bloat_acc.finish(stale_bytes, stale_files, opts.stale_access_days);

        let root_node = tree.node(tree.root_id());
        let root_counts = tree.dir_counts(tree.root_id());
        let total_bytes = root_node.size;
        let total_allocated = root_node.allocated;
        let total_files = root_counts.files;
        let total_dirs = root_counts.dirs;

        let mut extensions: Vec<ExtensionStat> = ext_stats
            .into_iter()
            .map(|(ext, mut st)| {
                if total_bytes > 0 {
                    st.percentage = (st.size as f64 / total_bytes as f64) * 100.0;
                }
                ExtensionStat { ext, ..st }
            })
            .collect();
        extensions.sort_by(|a, b| {
            b.size
                .cmp(&a.size)
                .then_with(|| b.count.cmp(&a.count))
                .then_with(|| a.ext.cmp(&b.ext))
        });

        let vol_info = get_volume_capacity(&abs_path, self.platform.as_ref());
        let btrfs_info = inspect_btrfs(
            &abs_path,
            Some(&vol_info),
            total_allocated,
            self.platform.as_ref(),
        );
        let duration_secs = start_time.elapsed().as_secs_f64();

        let mut snapshot = ScanSnapshot {
            id: new_uuid_v4(),
            created_at: now_rfc3339(),
            volume_path: extract_volume_root(&abs_path),
            root_path: root_path_str,
            total_bytes,
            total_allocated,
            total_files,
            total_dirs,
            duration_secs,
            recycle_bytes,
            syno_meta_bytes,
            hardlink_saved_bytes: hardlink_saved_bytes.load(Ordering::Relaxed),
            inaccessible_dirs,
            access_errors,
            extensions,
            volume_info: Some(vol_info),
            btrfs_info: Some(btrfs_info),
            bloat_report,
            tree: Arc::new(tree),
        };

        on_complete(&mut snapshot);

        {
            let mut guard = self.state.lock().expect("scanner lock poisoned");
            guard.active = false;
            guard.elapsed_seconds = duration_secs;
            guard.cancel_flag = None;
            guard.latest_result = Some(snapshot.clone());
        }
        let _ = self.tx.send(self.status());
        active_guard.disarm();

        Ok(snapshot)
    }

    fn set_current_path(&self, path: &str) {
        if let Ok(mut guard) = self.state.try_lock() {
            guard.current_path.clear();
            guard.current_path.push_str(path);
        }
    }

    fn finish_failed(&self, err_msg: String) {
        {
            let mut guard = self.state.lock().expect("scanner lock poisoned");
            guard.active = false;
            guard.elapsed_seconds = guard
                .start_time
                .map(|t| t.elapsed().as_secs_f64())
                .unwrap_or(0.0);
            guard.cancel_flag = None;
            guard.last_error = err_msg;
        }
        let _ = self.tx.send(self.status());
    }
}

struct ActiveResetGuard<'a> {
    scanner: &'a Scanner,
    disarmed: bool,
}

impl ActiveResetGuard<'_> {
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for ActiveResetGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            self.scanner.finish_failed(String::new());
        }
    }
}

struct TickerStop {
    flag: Mutex<bool>,
    cvar: Condvar,
}

impl TickerStop {
    fn new() -> Self {
        Self {
            flag: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn signal(&self) {
        let mut guard = self.flag.lock().expect("ticker lock poisoned");
        *guard = true;
        self.cvar.notify_all();
    }

    fn wait_timeout(&self, dur: Duration) -> bool {
        let guard = self.flag.lock().expect("ticker lock poisoned");
        if *guard {
            return true;
        }
        let (guard, _) = self
            .cvar
            .wait_timeout(guard, dur)
            .expect("ticker lock poisoned");
        *guard
    }
}

struct WorkItem {
    path: PathBuf,
    worker_id: u16,
    local_idx: u32,
    in_dsm_or_bloat: bool,
}

struct WorkQueueState {
    items: VecDeque<WorkItem>,
    in_flight: usize,
}

struct WorkQueue {
    state: Mutex<WorkQueueState>,
    cvar: Condvar,
}

impl WorkQueue {
    fn new(initial: WorkItem) -> Self {
        let mut items = VecDeque::new();
        items.push_back(initial);
        Self {
            state: Mutex::new(WorkQueueState {
                items,
                in_flight: 1,
            }),
            cvar: Condvar::new(),
        }
    }

    fn pop(&self, cancel: &AtomicBool) -> Option<WorkItem> {
        let mut guard = self.state.lock().expect("queue lock poisoned");
        loop {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(item) = guard.items.pop_front() {
                return Some(item);
            }
            if guard.in_flight == 0 {
                return None;
            }
            guard = self.cvar.wait(guard).expect("queue lock poisoned");
        }
    }

    fn push_batch(&self, batch: Vec<WorkItem>) {
        if batch.is_empty() {
            return;
        }
        let mut guard = self.state.lock().expect("queue lock poisoned");
        guard.in_flight += batch.len();
        for item in batch {
            guard.items.push_back(item);
        }
        self.cvar.notify_all();
    }

    fn complete_one(&self) {
        let mut guard = self.state.lock().expect("queue lock poisoned");
        guard.in_flight = guard.in_flight.saturating_sub(1);
        if guard.in_flight == 0 {
            self.cvar.notify_all();
        }
    }

    fn wake_all(&self) {
        self.cvar.notify_all();
    }
}

struct RawNode {
    parent_worker: u16,
    parent_local: u32,
    size: u64,
    allocated: u64,
    mtime: i64,
    mtime_nsec: u32,
    ino: u64,
    dev: u64,
    name_off: u32,
    name_len: u16,
    is_dir: bool,
    is_recycle: bool,
    is_syno_meta: bool,
    has_skipped_children: bool,
    has_error: bool,
}

#[derive(Default)]
struct WorkerArena {
    nodes: Vec<RawNode>,
    names: Vec<u8>,
    skipped_dirs: Vec<(u16, u32)>,
    dir_errors: Vec<(u16, u32, String, String)>,
    snapshot_roots: Vec<PathBuf>,
    stale_bytes: u64,
    stale_files: u64,
}

impl WorkerArena {
    fn push_name(&mut self, bytes: &[u8]) -> (u32, u16) {
        let clamped = bytes.len().min(u16::MAX as usize);
        let off = self.names.len() as u32;
        self.names.extend_from_slice(&bytes[..clamped]);
        (off, clamped as u16)
    }
}

struct TraverseCtx<'a> {
    opts: &'a ScanOptions,
    root_dev: u64,
    mounts: &'a HashSet<PathBuf>,
    excluder: &'a ExcludeMatcher,
    cancel_flag: &'a AtomicBool,
    seen_inodes: &'a [Mutex<HashSet<(u64, u64)>>; 16],
    hardlink_saved_bytes: &'a AtomicU64,
    stale_cutoff: Option<i64>,
    scanner: &'a Scanner,
}

fn run_worker(worker_id: u16, arena: &mut WorkerArena, queue: &WorkQueue, ctx: &TraverseCtx<'_>) {
    while let Some(item) = queue.pop(ctx.cancel_flag) {
        if ctx.cancel_flag.load(Ordering::Relaxed) {
            queue.complete_one();
            queue.wake_all();
            break;
        }

        ctx.scanner.scanned_dirs.fetch_add(1, Ordering::Relaxed);
        ctx.scanner.set_current_path(&item.path.to_string_lossy());

        let read_dir = match fs::read_dir(&item.path) {
            Ok(rd) => rd,
            Err(err) => {
                arena.dir_errors.push((
                    item.worker_id,
                    item.local_idx,
                    item.path.to_string_lossy().into_owned(),
                    err.to_string(),
                ));
                arena.skipped_dirs.push((item.worker_id, item.local_idx));
                queue.complete_one();
                continue;
            }
        };

        let mut pending_subdirs = Vec::new();
        let mut local_files = 0u64;
        let mut local_bytes = 0u64;

        for entry_res in read_dir {
            if ctx.cancel_flag.load(Ordering::Relaxed) {
                break;
            }
            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => {
                    arena.skipped_dirs.push((item.worker_id, item.local_idx));
                    continue;
                }
            };

            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(_) => {
                    arena.skipped_dirs.push((item.worker_id, item.local_idx));
                    continue;
                }
            };

            let resolved = match resolve_entry(hint_from_file_type(&ft), || entry.metadata()) {
                Ok(r) => r,
                Err(_) => {
                    arena.skipped_dirs.push((item.worker_id, item.local_idx));
                    continue;
                }
            };

            let os_name = entry.file_name();
            let name_lossy = os_name.to_string_lossy();

            match resolved {
                ResolvedEntry::Skip => continue,
                ResolvedEntry::Dir(cached_meta) => {
                    let entry_path = entry.path();
                    if is_virtual_system_dir(&entry_path) {
                        continue;
                    }

                    if ctx.opts.skip_snapshots
                        && (name_lossy == "#snapshot" || name_lossy == "@sharesnap")
                    {
                        if ctx.opts.scan_dsm_internals {
                            arena.snapshot_roots.push(entry_path);
                        }
                        continue;
                    }

                    if !ctx.opts.scan_dsm_internals && name_lossy.starts_with('@') {
                        continue;
                    }

                    if ctx.excluder.matches(&entry_path, &name_lossy) {
                        arena.skipped_dirs.push((item.worker_id, item.local_idx));
                        continue;
                    }

                    let meta = match cached_meta {
                        Some(m) => m,
                        None => match entry.metadata() {
                            Ok(m) => m,
                            Err(_) => {
                                arena.skipped_dirs.push((item.worker_id, item.local_idx));
                                continue;
                            }
                        },
                    };
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        continue;
                    }

                    let dev = meta_dev(&meta);
                    if ctx.opts.one_filesystem
                        && should_skip_mount_boundary(&entry_path, dev, ctx.root_dev, ctx.mounts)
                    {
                        continue;
                    }

                    let (mtime, mtime_nsec) = meta_mtime(&meta);
                    let ino = meta_ino(&meta);
                    let name_bytes = os_str_bytes(&os_name);
                    let (name_off, name_len) = arena.push_name(&name_bytes);
                    let child_local = arena.nodes.len() as u32;
                    let is_recycle = name_lossy == "#recycle";
                    let is_syno_meta = name_lossy == "@eaDir" || name_lossy == "@syno_ea";
                    let child_in_dsm =
                        item.in_dsm_or_bloat || is_dsm_system_or_bloat_dir(&name_lossy);

                    arena.nodes.push(RawNode {
                        parent_worker: item.worker_id,
                        parent_local: item.local_idx,
                        size: 0,
                        allocated: 0,
                        mtime,
                        mtime_nsec,
                        ino,
                        dev,
                        name_off,
                        name_len,
                        is_dir: true,
                        is_recycle,
                        is_syno_meta,
                        has_skipped_children: false,
                        has_error: false,
                    });

                    pending_subdirs.push(WorkItem {
                        path: entry_path,
                        worker_id,
                        local_idx: child_local,
                        in_dsm_or_bloat: child_in_dsm,
                    });
                }
                ResolvedEntry::File(cached_meta) => {
                    if !ctx.excluder.is_empty() {
                        let entry_path = entry.path();
                        if ctx.excluder.matches(&entry_path, &name_lossy) {
                            arena.skipped_dirs.push((item.worker_id, item.local_idx));
                            continue;
                        }
                    }

                    let meta = match cached_meta {
                        Some(m) => m,
                        None => match entry.metadata() {
                            Ok(m) => m,
                            Err(_) => {
                                arena.skipped_dirs.push((item.worker_id, item.local_idx));
                                continue;
                            }
                        },
                    };
                    if !meta.file_type().is_file() {
                        continue;
                    }

                    let logical_size = meta.len();
                    let dev = meta_dev(&meta);
                    let ino = meta_ino(&meta);
                    let (mtime, mtime_nsec) = meta_mtime(&meta);
                    let atime = meta_atime(&meta);
                    let (allocated, is_dup_hardlink) =
                        compute_allocated(&meta, dev, ino, logical_size, ctx.seen_inodes);

                    if is_dup_hardlink {
                        ctx.hardlink_saved_bytes
                            .fetch_add(logical_size, Ordering::Relaxed);
                    }

                    if !item.in_dsm_or_bloat
                        && let Some(cutoff) = ctx.stale_cutoff
                        && atime.max(mtime) < cutoff
                    {
                        arena.stale_bytes = arena.stale_bytes.saturating_add(logical_size);
                        arena.stale_files = arena.stale_files.saturating_add(1);
                    }

                    local_files += 1;
                    local_bytes = local_bytes.saturating_add(logical_size);

                    let name_bytes = os_str_bytes(&os_name);
                    let (name_off, name_len) = arena.push_name(&name_bytes);
                    arena.nodes.push(RawNode {
                        parent_worker: item.worker_id,
                        parent_local: item.local_idx,
                        size: logical_size,
                        allocated,
                        mtime,
                        mtime_nsec,
                        ino,
                        dev,
                        name_off,
                        name_len,
                        is_dir: false,
                        is_recycle: false,
                        is_syno_meta: false,
                        has_skipped_children: false,
                        has_error: false,
                    });
                }
            }
        }

        if local_files > 0 {
            ctx.scanner
                .scanned_files
                .fetch_add(local_files, Ordering::Relaxed);
            ctx.scanner
                .scanned_bytes
                .fetch_add(local_bytes, Ordering::Relaxed);
        }

        queue.push_batch(pending_subdirs);
        queue.complete_one();
    }
    queue.wake_all();
}

fn merge_worker_arenas(mut arenas: Vec<WorkerArena>) -> (ScanTree, u64, Vec<AccessError>) {
    let mut node_offsets = Vec::with_capacity(arenas.len());
    let mut name_offsets = Vec::with_capacity(arenas.len());
    let mut total_nodes = 0usize;
    let mut total_name_bytes = 0usize;

    for arena in &arenas {
        node_offsets.push(total_nodes as u32);
        name_offsets.push(total_name_bytes as u32);
        total_nodes += arena.nodes.len();
        total_name_bytes += arena.names.len();
    }

    let mut builder = ScanTreeBuilder::default();
    builder.nodes.reserve(total_nodes);
    builder.names.reserve(total_name_bytes);

    for (w_idx, arena) in arenas.iter_mut().enumerate() {
        let name_base = name_offsets[w_idx];
        builder.names.append(&mut arena.names);

        for raw in &arena.nodes {
            let parent = if raw.parent_worker == u16::MAX {
                NodeId::NONE
            } else {
                NodeId(node_offsets[raw.parent_worker as usize] + raw.parent_local)
            };
            let dev_idx = builder.intern_device(Some(raw.dev));
            builder.nodes.push(ArenaNode::new(
                raw.is_dir,
                raw.size,
                raw.allocated,
                raw.mtime,
                raw.mtime_nsec,
                raw.ino,
                dev_idx,
                name_base + raw.name_off,
                raw.name_len,
                parent,
                raw.is_recycle,
                raw.is_syno_meta,
                raw.has_skipped_children,
                raw.has_error,
            ));
        }
    }

    let mut inaccessible_dirs = 0u64;
    let mut access_errors = Vec::new();
    for arena in &arenas {
        for &(w, local) in &arena.skipped_dirs {
            let global = (node_offsets[w as usize] + local) as usize;
            if let Some(n) = builder.nodes.get_mut(global) {
                n.set_has_skipped_children(true);
            }
        }
        for (w, local, path, err_msg) in &arena.dir_errors {
            let global = node_offsets[*w as usize] + *local;
            if let Some(n) = builder.nodes.get_mut(global as usize) {
                n.set_has_error(true);
                n.set_has_skipped_children(true);
            }
            builder.errors.insert(global, err_msg.clone());
            inaccessible_dirs += 1;
            if access_errors.len() < MAX_ACCESS_ERRORS {
                access_errors.push(AccessError {
                    path: path.clone(),
                    error: err_msg.clone(),
                });
            }
        }
    }

    (builder.finish(), inaccessible_dirs, access_errors)
}

fn aggregate_and_sort(
    tree: &mut ScanTree,
    root_path: &str,
    scan_dsm_internals: bool,
) -> (HashMap<String, ExtensionStat>, BloatAccumulator, u64, u64) {
    let mut ext_stats: HashMap<String, ExtensionStat> = HashMap::new();
    let mut bloat_acc = BloatAccumulator::default();
    let mut recycle_bytes = 0u64;
    let mut syno_meta_bytes = 0u64;

    if tree.is_empty() {
        return (ext_stats, bloat_acc, recycle_bytes, syno_meta_bytes);
    }

    struct Frame {
        id: NodeId,
        expanded: bool,
        in_recycle: bool,
        in_syno_meta: bool,
        bloat_cat: Option<BloatCategory>,
        is_bloat_root: bool,
        path: String,
    }

    let root_id = tree.root_id();
    let root_name = tree.name_lossy(root_id).into_owned();
    let root_bloat = if scan_dsm_internals {
        classify_bloat_dir(&root_name)
    } else {
        None
    };

    let mut stack = vec![Frame {
        id: root_id,
        expanded: false,
        in_recycle: tree.node(root_id).is_recycle() || root_name == "#recycle",
        in_syno_meta: tree.node(root_id).is_syno_meta()
            || root_name == "@eaDir"
            || root_name == "@syno_ea",
        bloat_cat: root_bloat,
        is_bloat_root: root_bloat.is_some(),
        path: root_path.to_string(),
    }];

    while let Some(frame) = stack.pop() {
        let node = tree.node(frame.id);
        if !node.is_dir() {
            continue;
        }

        if !frame.expanded {
            let first = node.first_child as usize;
            let count = node.child_count() as usize;
            let child_ids: Vec<NodeId> = tree.children_ids[first..first + count].to_vec();

            stack.push(Frame {
                id: frame.id,
                expanded: true,
                in_recycle: frame.in_recycle,
                in_syno_meta: frame.in_syno_meta,
                bloat_cat: frame.bloat_cat,
                is_bloat_root: frame.is_bloat_root,
                path: frame.path.clone(),
            });

            for cid in child_ids {
                let cnode = tree.node(cid);
                if !cnode.is_dir() {
                    continue;
                }
                let cname = tree.name_lossy(cid);
                let c_recycle = frame.in_recycle || cnode.is_recycle() || cname == "#recycle";
                let c_syno = frame.in_syno_meta
                    || cnode.is_syno_meta()
                    || cname == "@eaDir"
                    || cname == "@syno_ea";
                let own_bloat = if scan_dsm_internals && frame.bloat_cat.is_none() {
                    classify_bloat_dir(&cname)
                } else {
                    None
                };
                let c_bloat = frame.bloat_cat.or(own_bloat);
                let c_path = join_unix_path(&frame.path, &cname);
                stack.push(Frame {
                    id: cid,
                    expanded: false,
                    in_recycle: c_recycle,
                    in_syno_meta: c_syno,
                    bloat_cat: c_bloat,
                    is_bloat_root: own_bloat.is_some(),
                    path: c_path,
                });
            }
            continue;
        }

        let first = node.first_child as usize;
        let count = node.child_count() as usize;
        let mut dir_logical = 0u64;
        let mut dir_allocated = 0u64;
        let mut dir_files = 0u64;
        let mut dir_dirs = 0u64;
        let mut any_child_skipped = node.has_skipped_children();

        for idx in first..first + count {
            let cid = tree.children_ids[idx];
            let child = &tree.nodes[cid.0 as usize];
            dir_logical = dir_logical.saturating_add(child.size);
            dir_allocated = dir_allocated.saturating_add(child.allocated);

            if child.is_dir() {
                let c_counts = tree.dir_counts.get(&cid.0).copied().unwrap_or_default();
                dir_files = dir_files.saturating_add(c_counts.files);
                dir_dirs = dir_dirs.saturating_add(1).saturating_add(c_counts.dirs);
                if child.has_skipped_children() {
                    any_child_skipped = true;
                }
            } else {
                dir_files = dir_files.saturating_add(1);
                if frame.in_recycle {
                    recycle_bytes = recycle_bytes.saturating_add(child.size);
                }
                if frame.in_syno_meta {
                    syno_meta_bytes = syno_meta_bytes.saturating_add(child.size);
                }

                let cname = String::from_utf8_lossy(
                    &tree.names[child.name_off as usize
                        ..child.name_off as usize + child.name_len as usize],
                );
                let ext = extract_extension(&cname);
                let st = ext_stats
                    .entry(ext.clone())
                    .or_insert_with(|| ExtensionStat {
                        ext,
                        size: 0,
                        allocated: 0,
                        count: 0,
                        percentage: 0.0,
                    });
                st.size = st.size.saturating_add(child.size);
                st.allocated = st.allocated.saturating_add(child.allocated);
                st.count = st.count.saturating_add(1);
            }
        }

        if frame.is_bloat_root
            && let Some(cat) = frame.bloat_cat
        {
            bloat_acc.record_dir_root(cat, frame.path, dir_logical, dir_allocated, dir_files);
        }

        let dnode = &mut tree.nodes[frame.id.0 as usize];
        dnode.size = dir_logical;
        dnode.allocated = dir_allocated;
        if any_child_skipped {
            dnode.set_has_skipped_children(true);
        }
        tree.dir_counts.insert(
            frame.id.0,
            DirCounts {
                files: dir_files,
                dirs: dir_dirs,
            },
        );

        let nodes_ref = &tree.nodes;
        let names_ref = &tree.names;
        tree.children_ids[first..first + count].sort_by(|&a, &b| {
            let na = &nodes_ref[a.0 as usize];
            let nb = &nodes_ref[b.0 as usize];
            nb.size.cmp(&na.size).then_with(|| {
                let sa =
                    &names_ref[na.name_off as usize..na.name_off as usize + na.name_len as usize];
                let sb =
                    &names_ref[nb.name_off as usize..nb.name_off as usize + nb.name_len as usize];
                sa.cmp(sb)
            })
        });
    }

    (ext_stats, bloat_acc, recycle_bytes, syno_meta_bytes)
}

fn collect_snapshot_bloat(
    snap_roots: &[PathBuf],
    platform: &dyn PlatformOps,
    opts: &ScanOptions,
    mounts: &HashSet<PathBuf>,
    root_dev: u64,
    cancel_flag: &AtomicBool,
    bloat_acc: &mut BloatAccumulator,
) {
    let mut seen_inodes = HashSet::new();
    let mut files_seen = 0usize;
    let mut fiemap_calls = 0usize;

    for snap_root in snap_roots {
        if cancel_flag.load(Ordering::Relaxed) || files_seen >= MAX_SNAPSHOT_BLOAT_FILES {
            break;
        }
        let Ok(root_rd) = fs::read_dir(snap_root) else {
            continue;
        };

        let mut logical_sum = 0u64;
        let mut alloc_sum = 0u64;
        let mut file_count = 0u64;
        let mut stack: Vec<fs::ReadDir> = vec![root_rd];

        while let Some(mut rd) = stack.pop() {
            if cancel_flag.load(Ordering::Relaxed) || files_seen >= MAX_SNAPSHOT_BLOAT_FILES {
                break;
            }
            while let Some(entry_res) = rd.next() {
                if cancel_flag.load(Ordering::Relaxed) || files_seen >= MAX_SNAPSHOT_BLOAT_FILES {
                    break;
                }
                let Ok(entry) = entry_res else {
                    continue;
                };
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let Ok(resolved) = resolve_entry(hint_from_file_type(&ft), || entry.metadata())
                else {
                    continue;
                };
                let path = entry.path();
                let meta = match resolved {
                    ResolvedEntry::Skip => continue,
                    ResolvedEntry::Dir(cached_meta) => {
                        let meta = match cached_meta {
                            Some(m) => m,
                            None => {
                                let Ok(m) = entry.metadata() else {
                                    continue;
                                };
                                m
                            }
                        };
                        if !meta.file_type().is_symlink()
                            && meta.is_dir()
                            && (!opts.one_filesystem
                                || !should_skip_mount_boundary(
                                    &path,
                                    meta_dev(&meta),
                                    root_dev,
                                    mounts,
                                ))
                            && let Ok(sub_rd) = fs::read_dir(&path)
                        {
                            stack.push(rd);
                            stack.push(sub_rd);
                            break;
                        }
                        continue;
                    }
                    ResolvedEntry::File(cached_meta) => {
                        let meta = match cached_meta {
                            Some(m) => m,
                            None => {
                                let Ok(m) = entry.metadata() else {
                                    continue;
                                };
                                m
                            }
                        };
                        if !meta.file_type().is_file() {
                            continue;
                        }
                        meta
                    }
                };
                files_seen += 1;
                file_count += 1;
                let logical = meta.len();
                logical_sum = logical_sum.saturating_add(logical);

                let dev = meta_dev(&meta);
                let ino = meta_ino(&meta);
                if meta_nlink(&meta) > 1 && !seen_inodes.insert((dev, ino)) {
                    continue;
                }

                let mut allocated = raw_blocks_bytes(&meta, logical);
                if fiemap_calls < MAX_SNAPSHOT_FIEMAP_CALLS && logical > 0 {
                    fiemap_calls += 1;
                    if let Ok(ext) = platform.inspect_extents(&path, logical)
                        && ext.shared_bytes > 0
                    {
                        allocated = ext.physical_non_shared;
                    }
                }
                alloc_sum = alloc_sum.saturating_add(allocated);
            }
        }

        bloat_acc.record_dir_root(
            BloatCategory::Snapshots,
            snap_root.to_string_lossy().into_owned(),
            logical_sum,
            alloc_sum,
            file_count,
        );
    }
}

pub(crate) fn should_skip_mount_boundary(
    entry_path: &Path,
    entry_dev: u64,
    root_dev: u64,
    mounts: &HashSet<PathBuf>,
) -> bool {
    if !mounts.is_empty() {
        if mounts.contains(entry_path) {
            return true;
        }
        #[cfg(not(target_os = "linux"))]
        {
            if mounts.len() == 1 && mounts.contains(Path::new("/")) && entry_dev != root_dev {
                return true;
            }
        }
        return false;
    }
    entry_dev != root_dev
}

fn is_virtual_system_dir(path: &Path) -> bool {
    matches!(path.to_str(), Some("/proc" | "/sys" | "/dev" | "/run"))
}

fn clean_abs_path(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_relative() {
        std::env::current_dir()?.join(path)
    } else {
        path.to_path_buf()
    };
    Ok(lexical_clean(&abs))
}

#[derive(Debug, Default)]
struct ExcludeMatcher {
    abs_prefixes: Vec<String>,
    name_globs: Vec<String>,
}

impl ExcludeMatcher {
    fn compile(patterns: &[String]) -> Self {
        let mut m = Self::default();
        for raw in patterns {
            let p = raw.trim();
            if p.is_empty() {
                continue;
            }
            if p.starts_with('/') {
                let clean = lexical_clean(Path::new(p));
                let clean_str = clean.to_string_lossy().into_owned();
                if clean_str != "/" {
                    m.abs_prefixes.push(clean_str);
                }
            } else {
                m.name_globs.push(p.to_string());
            }
        }
        m
    }

    fn is_empty(&self) -> bool {
        self.abs_prefixes.is_empty() && self.name_globs.is_empty()
    }

    fn matches(&self, full_path: &Path, base_name: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        if !self.abs_prefixes.is_empty() {
            let full_str = full_path.to_string_lossy();
            for prefix in &self.abs_prefixes {
                if full_str == *prefix
                    || (full_str.starts_with(prefix.as_str())
                        && full_str.as_bytes().get(prefix.len()) == Some(&b'/'))
                {
                    return true;
                }
            }
        }
        for glob in &self.name_globs {
            if glob_match(glob, base_name) {
                return true;
            }
        }
        false
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    if !pattern.contains(['*', '?', '[']) {
        return pattern == text;
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_chars(&p, &t)
}

fn glob_match_chars(p: &[char], t: &[char]) -> bool {
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '[' {
            if let Some((matched, next_pi)) = match_char_class(&p[pi..], t[ti]) {
                if matched {
                    pi += next_pi;
                    ti += 1;
                    continue;
                }
            } else if p[pi] == t[ti] {
                pi += 1;
                ti += 1;
                continue;
            }
            if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ti += 1;
                ti = star_ti;
            } else {
                return false;
            }
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_char_class(p: &[char], ch: char) -> Option<(bool, usize)> {
    let mut i = 1usize;
    if i >= p.len() {
        return None;
    }
    let negate = p[i] == '!' || p[i] == '^';
    if negate {
        i += 1;
    }
    let mut matched = false;
    let first = i;
    while i < p.len() {
        if p[i] == ']' && i > first {
            return Some((if negate { !matched } else { matched }, i + 1));
        }
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            let start = p[i];
            let end = p[i + 2];
            if start <= ch && ch <= end {
                matched = true;
            }
            i += 3;
        } else {
            if p[i] == ch {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryHint {
    Dir,
    File,
    Skip,
    Unknown,
}

#[derive(Debug)]
pub(crate) enum ResolvedEntry {
    Dir(Option<fs::Metadata>),
    File(Option<fs::Metadata>),
    Skip,
}

pub(crate) fn hint_from_file_type(ft: &fs::FileType) -> EntryHint {
    if ft.is_symlink() || is_special_file_type(ft) {
        EntryHint::Skip
    } else if ft.is_dir() {
        EntryHint::Dir
    } else if ft.is_file() {
        EntryHint::File
    } else {
        EntryHint::Unknown
    }
}

pub(crate) fn resolve_entry(
    hint: EntryHint,
    get_meta: impl FnOnce() -> io::Result<fs::Metadata>,
) -> io::Result<ResolvedEntry> {
    match hint {
        EntryHint::Skip => Ok(ResolvedEntry::Skip),
        EntryHint::Dir => Ok(ResolvedEntry::Dir(None)),
        EntryHint::File => Ok(ResolvedEntry::File(None)),
        EntryHint::Unknown => {
            let meta = get_meta()?;
            let mft = meta.file_type();
            if mft.is_symlink() || is_special_file_type(&mft) {
                Ok(ResolvedEntry::Skip)
            } else if mft.is_dir() {
                Ok(ResolvedEntry::Dir(Some(meta)))
            } else if mft.is_file() {
                Ok(ResolvedEntry::File(Some(meta)))
            } else {
                Ok(ResolvedEntry::Skip)
            }
        }
    }
}

#[cfg(unix)]
fn is_special_file_type(ft: &fs::FileType) -> bool {
    use std::os::unix::fs::FileTypeExt;
    ft.is_block_device() || ft.is_char_device() || ft.is_fifo() || ft.is_socket()
}

#[cfg(not(unix))]
fn is_special_file_type(_ft: &fs::FileType) -> bool {
    false
}

#[cfg(unix)]
fn os_str_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    s.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_str_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().as_bytes().to_vec()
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
    1
}

#[cfg(unix)]
fn meta_mtime(meta: &fs::Metadata) -> (i64, u32) {
    use std::os::unix::fs::MetadataExt;
    (meta.mtime(), meta.mtime_nsec().clamp(0, 999_999_999) as u32)
}

#[cfg(not(unix))]
fn meta_mtime(meta: &fs::Metadata) -> (i64, u32) {
    use std::time::UNIX_EPOCH;
    let secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (secs, 0)
}

#[cfg(unix)]
fn meta_atime(meta: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.atime()
}

#[cfg(not(unix))]
fn meta_atime(meta: &fs::Metadata) -> i64 {
    use std::time::UNIX_EPOCH;
    meta.accessed()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn raw_blocks_bytes(meta: &fs::Metadata, logical_size: u64) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let bytes = meta.blocks().saturating_mul(512);
    if bytes == 0 && logical_size > 0 {
        logical_size
    } else {
        bytes
    }
}

#[cfg(not(unix))]
fn raw_blocks_bytes(_meta: &fs::Metadata, logical_size: u64) -> u64 {
    logical_size
}

fn compute_allocated(
    meta: &fs::Metadata,
    dev: u64,
    ino: u64,
    logical_size: u64,
    seen_inodes: &[Mutex<HashSet<(u64, u64)>>; 16],
) -> (u64, bool) {
    if meta_nlink(meta) > 1 {
        let stripe = ((ino.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ dev) as usize) & 15;
        let mut guard = seen_inodes[stripe].lock().expect("inode lock poisoned");
        let is_new = guard.insert((dev, ino));
        drop(guard);
        if !is_new {
            return (0, true);
        }
    }
    (raw_blocks_bytes(meta, logical_size), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::BloatCategory;
    use crate::platform::{ExtentSummary, MockPlatform, RealPlatform};
    use crate::tree_json::write_snapshot_json;
    use std::fs::{File, FileTimes};
    use std::time::SystemTime;

    #[test]
    fn scans_bloat_hardlinks_symlinks_excludes_and_stale_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join("@synologydrive")).unwrap();
        fs::create_dir_all(root.join("#recycle")).unwrap();
        fs::create_dir_all(root.join("@eaDir")).unwrap();
        fs::create_dir_all(root.join("@docker/overlay2")).unwrap();
        fs::create_dir_all(root.join("#snapshot/snap1")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join("media")).unwrap();

        fs::write(root.join("@synologydrive/chunk.bin"), vec![1u8; 1000]).unwrap();
        fs::write(root.join("#recycle/old.mkv"), vec![2u8; 2000]).unwrap();
        fs::write(root.join("@eaDir/thumb.jpg"), vec![3u8; 500]).unwrap();
        fs::write(root.join("@docker/overlay2/layer.tar"), vec![4u8; 4000]).unwrap();
        fs::write(root.join("#snapshot/snap1/dup.bin"), vec![5u8; 8000]).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), vec![6u8; 9000]).unwrap();

        // 400-day-old regular user file
        let stale_path = root.join("media/archive.bin");
        fs::write(&stale_path, vec![7u8; 1500]).unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(400 * 86_400);
        let f = File::options().write(true).open(&stale_path).unwrap();
        f.set_times(
            FileTimes::new()
                .set_accessed(old_time)
                .set_modified(old_time),
        )
        .unwrap();

        // Hardlinked pair (16 KiB ensures distinct disk blocks on APFS/ext4/btrfs)
        let hl1 = root.join("media/orig.dat");
        let hl2 = root.join("media/link.dat");
        fs::write(&hl1, vec![8u8; 16 * 1024]).unwrap();
        fs::hard_link(&hl1, &hl2).unwrap();

        // External symlink pointing outside root
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.bin"), vec![9u8; 50_000]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), root.join("escape_link")).unwrap();

        let scanner = Scanner::new(Arc::new(RealPlatform));
        let opts = ScanOptions {
            skip_snapshots: true,
            one_filesystem: true,
            scan_dsm_internals: true,
            stale_access_days: 365,
            exclude_patterns: vec!["node_modules".to_string()],
            estimated_bytes: 0,
        };
        let snap = scanner.scan_path(root, opts).unwrap();

        let expected_active_bytes = 1000 + 2000 + 500 + 4000 + 1500 + (16 * 1024) + (16 * 1024);
        assert_eq!(snap.total_bytes, expected_active_bytes);
        assert_eq!(snap.total_files, 7);
        assert_eq!(snap.hardlink_saved_bytes, 16 * 1024);
        assert_eq!(snap.recycle_bytes, 2000);
        assert_eq!(snap.syno_meta_bytes, 500);

        let drive = snap
            .bloat_report
            .get(BloatCategory::SynologyDrive)
            .expect("missing SynologyDrive bloat entry");
        assert_eq!(drive.logical_bytes, 1000);
        assert_eq!(drive.file_count, 1);

        let recycle = snap
            .bloat_report
            .get(BloatCategory::RecycleBin)
            .expect("missing RecycleBin bloat entry");
        assert_eq!(recycle.logical_bytes, 2000);
        assert_eq!(recycle.file_count, 1);

        let ea = snap
            .bloat_report
            .get(BloatCategory::SynoMetadata)
            .expect("missing SynoMetadata bloat entry");
        assert_eq!(ea.logical_bytes, 500);
        assert_eq!(ea.file_count, 1);

        let docker = snap
            .bloat_report
            .get(BloatCategory::Docker)
            .expect("missing Docker bloat entry");
        assert_eq!(docker.logical_bytes, 4000);
        assert_eq!(docker.file_count, 1);

        let snaps = snap
            .bloat_report
            .get(BloatCategory::Snapshots)
            .expect("missing Snapshots bloat entry");
        assert_eq!(snaps.logical_bytes, 8000);
        assert_eq!(snaps.file_count, 1);

        assert_eq!(snap.bloat_report.stale_bytes, 1500);
        assert_eq!(snap.bloat_report.stale_files, 1);
        assert_eq!(snap.bloat_report.stale_access_days, 365);

        // Root node had `node_modules` excluded, so has_skipped_children must be set
        assert!(snap.tree.node(snap.tree.root_id()).has_skipped_children());
        // `media` had no excluded/EACCES children, so has_skipped_children must be false
        let media_id = snap
            .tree
            .children(snap.tree.root_id())
            .iter()
            .copied()
            .find(|&id| snap.tree.name_lossy(id) == "media")
            .unwrap();
        assert!(!snap.tree.node(media_id).has_skipped_children());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_filename_serializes_lossy_json_while_preserving_raw_os_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let raw_bytes = b"bad_\xff_name.bin";
        let raw_name = OsStr::from_bytes(raw_bytes);
        let raw_path = root.join(raw_name);

        let scanner = Scanner::new(Arc::new(RealPlatform));

        match fs::write(&raw_path, vec![42u8; 128]) {
            Ok(()) => {
                let snap = scanner.scan_path(root, ScanOptions::default()).unwrap();
                let mut json_buf = Vec::new();
                write_snapshot_json(&mut json_buf, &snap, 0, true).unwrap();
                let json_str =
                    String::from_utf8(json_buf).expect("JSON output must be valid UTF-8");
                assert!(
                    json_str.contains("bad_\u{fffd}_name.bin"),
                    "expected replacement char in JSON: {json_str}"
                );
                let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
                assert_eq!(
                    parsed["root"]["children"][0]["name"].as_str(),
                    Some("bad_\u{fffd}_name.bin")
                );

                let child_id = snap.tree.children(snap.tree.root_id())[0];
                let os_path = snap.tree.node_os_path(child_id, root);
                assert_eq!(os_path.file_name().unwrap(), raw_name);
                assert_eq!(fs::metadata(&os_path).unwrap().len(), 128);
            }
            Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => {
                // macOS APFS forbids non-UTF8 bytes on disk; verify ScanTree + write_snapshot_json +
                // node_os_path -> fs::metadata preserves raw 0xff all the way to the OS syscall.
                let mut builder = ScanTreeBuilder::default();
                let (r_off, r_len) = builder.push_name(b"root");
                builder.nodes.push(ArenaNode::new(
                    true,
                    128,
                    4096,
                    0,
                    0,
                    1,
                    0,
                    r_off,
                    r_len,
                    NodeId::NONE,
                    false,
                    false,
                    false,
                    false,
                ));
                let (c_off, c_len) = builder.push_name(raw_bytes);
                builder.nodes.push(ArenaNode::new(
                    false,
                    128,
                    4096,
                    0,
                    0,
                    2,
                    0,
                    c_off,
                    c_len,
                    NodeId(0),
                    false,
                    false,
                    false,
                    false,
                ));
                builder
                    .dir_counts
                    .insert(0, DirCounts { files: 1, dirs: 0 });
                let tree = builder.finish();
                let snap = ScanSnapshot {
                    id: "apfs-fallback".to_string(),
                    created_at: now_rfc3339(),
                    volume_path: "/".to_string(),
                    root_path: root.to_string_lossy().into_owned(),
                    total_bytes: 128,
                    total_allocated: 4096,
                    total_files: 1,
                    total_dirs: 0,
                    duration_secs: 0.01,
                    recycle_bytes: 0,
                    syno_meta_bytes: 0,
                    hardlink_saved_bytes: 0,
                    inaccessible_dirs: 0,
                    access_errors: Vec::new(),
                    extensions: Vec::new(),
                    volume_info: None,
                    btrfs_info: None,
                    bloat_report: Default::default(),
                    tree: Arc::new(tree),
                };

                let mut json_buf = Vec::new();
                write_snapshot_json(&mut json_buf, &snap, 0, true).unwrap();
                let json_str =
                    String::from_utf8(json_buf).expect("JSON output must be valid UTF-8");
                assert!(json_str.contains("bad_\u{fffd}_name.bin"));

                let child_id = snap.tree.children(snap.tree.root_id())[0];
                let os_path = snap.tree.node_os_path(child_id, root);
                assert_eq!(os_path.file_name().unwrap(), raw_name);
                // On APFS the file wasn't created due to EILSEQ; verify the OS path preserves raw 0xff.
                let meta_err = fs::metadata(&os_path).unwrap_err();
                assert!(matches!(
                    meta_err.raw_os_error(),
                    Some(libc::EILSEQ | libc::ENOENT)
                ));
            }
            Err(e) => panic!("unexpected fs::write error: {e}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn inaccessible_directory_records_error_and_marks_skipped_children() {
        use std::os::unix::fs::PermissionsExt;

        // SAFETY: `geteuid()` has no preconditions and is thread-safe.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let parent = root.join("album");
        let locked = parent.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(parent.join("track.flac"), vec![1u8; 2048]).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let scanner = Scanner::new(Arc::new(RealPlatform));
        let snap = scanner.scan_path(root, ScanOptions::default()).unwrap();

        // Restore permissions so TempDir cleanup succeeds cleanly.
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o755));

        assert_eq!(snap.inaccessible_dirs, 1);
        assert_eq!(snap.access_errors.len(), 1);
        assert!(snap.tree.node(snap.tree.root_id()).has_skipped_children());

        let album_id = snap
            .tree
            .children(snap.tree.root_id())
            .iter()
            .copied()
            .find(|&id| snap.tree.name_lossy(id) == "album")
            .unwrap();
        assert!(snap.tree.node(album_id).has_skipped_children());

        let locked_id = snap
            .tree
            .children(album_id)
            .iter()
            .copied()
            .find(|&id| snap.tree.name_lossy(id) == "locked")
            .unwrap();
        assert!(snap.tree.node(locked_id).has_error());
        assert!(snap.tree.node_error(locked_id).is_some());
    }

    #[test]
    fn scanner_cancel_and_concurrent_scan_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..30 {
            let sub = root.join(format!("d_{i:02}"));
            fs::create_dir_all(&sub).unwrap();
            for j in 0..20 {
                fs::write(sub.join(format!("f_{j:02}.dat")), b"data").unwrap();
            }
        }

        let scanner = Arc::new(Scanner::new(Arc::new(RealPlatform)));
        let s2 = Arc::clone(&scanner);
        let root_clone = root.to_path_buf();
        let handle = std::thread::spawn(move || s2.scan_path(&root_clone, ScanOptions::default()));

        // Wait briefly for scan to become active or finish.
        for _ in 0..200 {
            if scanner.is_active() {
                // Concurrent scan attempt while active should return AlreadyInProgress
                let dup = scanner.scan_path(root, ScanOptions::default());
                if let Err(ScanError::AlreadyInProgress) = dup {
                    scanner.cancel();
                    break;
                }
                scanner.cancel();
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }

        let res = handle.join().unwrap();
        assert!(matches!(res, Ok(_) | Err(ScanError::Cancelled)));
        assert!(!scanner.is_active());
    }

    #[test]
    fn btrfs_subvolumes_traverse_while_mount_points_stop() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("photos")).unwrap();
        fs::create_dir_all(root.join("usb_mount")).unwrap();
        fs::write(root.join("photos/pic.jpg"), vec![1u8; 512]).unwrap();
        fs::write(root.join("usb_mount/ext.bin"), vec![2u8; 4096]).unwrap();

        let platform = Arc::new(
            MockPlatform::default()
                .with_mount_point(root)
                .with_mount_point(root.join("usb_mount")),
        );
        let scanner = Scanner::new(platform);
        let snap = scanner
            .scan_path(
                root,
                ScanOptions {
                    one_filesystem: true,
                    ..ScanOptions::default()
                },
            )
            .unwrap();
        assert_eq!(snap.total_files, 1);
        assert_eq!(snap.total_bytes, 512);

        let mounts = HashSet::from([PathBuf::from("/"), PathBuf::from("/volume1")]);
        assert!(!should_skip_mount_boundary(
            Path::new("/volume1/photos"),
            99,
            42,
            &mounts
        ));
        let mounts_with_usb = HashSet::from([
            PathBuf::from("/"),
            PathBuf::from("/volume1"),
            PathBuf::from("/volume1/usb_mount"),
        ]);
        assert!(should_skip_mount_boundary(
            Path::new("/volume1/usb_mount"),
            100,
            42,
            &mounts_with_usb
        ));
        assert!(should_skip_mount_boundary(
            Path::new("/mnt/other"),
            100,
            42,
            &HashSet::new()
        ));
    }

    #[test]
    fn snapshot_bloat_respects_fiemap_shared_extents_without_polluting_user_tree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join("#snapshot/GMT+00")).unwrap();
        fs::write(root.join("docs/a.txt"), vec![1u8; 1024]).unwrap();
        let snap_file = root.join("#snapshot/GMT+00/a.txt");
        fs::write(&snap_file, vec![1u8; 4096]).unwrap();

        let platform = Arc::new(MockPlatform::default().with_extent(
            &snap_file,
            ExtentSummary {
                first_lba: 100,
                physical_non_shared: 512,
                shared_bytes: 3584,
                extent_digest: None,
            },
        ));
        let scanner = Scanner::new(platform);
        let snap = scanner
            .scan_path(
                root,
                ScanOptions {
                    skip_snapshots: true,
                    scan_dsm_internals: true,
                    ..ScanOptions::default()
                },
            )
            .unwrap();

        assert_eq!(snap.total_files, 1);
        assert_eq!(snap.total_bytes, 1024);
        let snap_entry = snap.bloat_report.get(BloatCategory::Snapshots).unwrap();
        assert_eq!(snap_entry.logical_bytes, 4096);
        assert_eq!(snap_entry.allocated_bytes, 512);
        assert_eq!(snap_entry.file_count, 1);
    }

    #[test]
    fn scanner_handles_missing_and_non_dir_paths_and_subscribes_progress() {
        let scanner = Scanner::new(Arc::new(RealPlatform));
        let mut rx = scanner.subscribe();

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("single.txt");
        fs::write(&file, b"hello").unwrap();

        assert!(matches!(
            scanner.scan_path(&dir.path().join("does_not_exist"), ScanOptions::default()),
            Err(ScanError::PathNotFound(_))
        ));
        assert!(matches!(
            scanner.scan_path(&file, ScanOptions::default()),
            Err(ScanError::NotADirectory(_))
        ));

        fs::write(dir.path().join("ok.txt"), b"world").unwrap();
        let snap = scanner
            .scan_path(dir.path(), ScanOptions::default())
            .unwrap();
        assert!(!scanner.is_active());
        let final_prog = rx.try_recv().unwrap();
        assert!(!final_prog.active);
        assert!(final_prog.has_result);
        assert_eq!(final_prog.snapshot_id, snap.id);
    }

    #[test]
    fn exclude_matcher_handles_globs_and_prefixes() {
        let m = ExcludeMatcher::compile(&[
            "*.tmp".to_string(),
            "/volume1/scratch".to_string(),
            "cache-[0-9]".to_string(),
        ]);
        assert!(m.matches(Path::new("/a/b/foo.tmp"), "foo.tmp"));
        assert!(m.matches(Path::new("/volume1/scratch/file"), "file"));
        assert!(!m.matches(Path::new("/volume1/scratch2/file"), "file"));
        assert!(m.matches(Path::new("/a/cache-3"), "cache-3"));
        assert!(!m.matches(Path::new("/a/cache-x"), "cache-x"));
    }

    #[test]
    fn respects_skip_snapshots_false_and_scan_dsm_internals_false() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("#snapshot/s1")).unwrap();
        fs::create_dir_all(root.join("#recycle")).unwrap();
        fs::create_dir_all(root.join("@docker")).unwrap();
        fs::write(root.join("#snapshot/s1/a.bin"), vec![1u8; 500]).unwrap();
        fs::write(root.join("#recycle/b.bin"), vec![2u8; 300]).unwrap();
        fs::write(root.join("@docker/c.bin"), vec![3u8; 700]).unwrap();
        fs::write(root.join("live.bin"), vec![4u8; 200]).unwrap();

        let scanner = Scanner::new(Arc::new(RealPlatform));

        let with_snaps = scanner
            .scan_path(
                root,
                ScanOptions {
                    skip_snapshots: false,
                    scan_dsm_internals: true,
                    ..ScanOptions::default()
                },
            )
            .unwrap();
        assert_eq!(with_snaps.total_bytes, 500 + 300 + 700 + 200);
        assert_eq!(
            with_snaps
                .bloat_report
                .get(BloatCategory::Snapshots)
                .unwrap()
                .logical_bytes,
            500
        );

        let no_internals = scanner
            .scan_path(
                root,
                ScanOptions {
                    skip_snapshots: true,
                    scan_dsm_internals: false,
                    ..ScanOptions::default()
                },
            )
            .unwrap();
        assert_eq!(no_internals.total_bytes, 300 + 200);
        assert_eq!(no_internals.recycle_bytes, 300);
        assert!(no_internals.bloat_report.entries.is_empty());
    }

    #[test]
    fn cancelled_scan_retains_error_and_emits_single_terminal_progress() {
        use crate::platform::{ExtentSummary, PoolInfo};
        use std::sync::OnceLock;

        struct CancelOnMountCheckPlatform {
            scanner: OnceLock<Arc<Scanner>>,
        }

        impl PlatformOps for CancelOnMountCheckPlatform {
            fn pool_for_dev(&self, dev: u64, path: &Path) -> PoolInfo {
                PoolInfo {
                    id: dev,
                    mount_path: path.to_string_lossy().into_owned(),
                    fs_type: "mock".to_string(),
                    is_rotational: false,
                }
            }

            fn inspect_extents(
                &self,
                _path: &Path,
                logical_size: u64,
            ) -> io::Result<ExtentSummary> {
                Ok(ExtentSummary {
                    first_lba: 0,
                    physical_non_shared: logical_size,
                    shared_bytes: 0,
                    extent_digest: None,
                })
            }

            fn dedupe_extents(&self, _keeper: &Path, _target: &Path, _len: u64) -> io::Result<u64> {
                Err(io::Error::new(io::ErrorKind::Unsupported, "mock"))
            }

            fn mount_points(&self) -> HashSet<PathBuf> {
                if let Some(s) = self.scanner.get() {
                    s.cancel();
                }
                HashSet::new()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("file.bin"), b"payload").unwrap();

        let platform = Arc::new(CancelOnMountCheckPlatform {
            scanner: OnceLock::new(),
        });
        let scanner = Arc::new(Scanner::new(platform.clone()));
        platform.scanner.set(Arc::clone(&scanner)).ok();

        let mut rx = scanner.subscribe();
        let res = scanner.scan_path(dir.path(), ScanOptions::default());
        assert!(matches!(res, Err(ScanError::Cancelled)));
        assert!(!scanner.is_active());
        assert_eq!(scanner.status().error, ScanError::Cancelled.to_string());

        let mut terminal_events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if !ev.active {
                terminal_events.push(ev);
            }
        }
        assert_eq!(terminal_events.len(), 1);
        assert_eq!(terminal_events[0].error, ScanError::Cancelled.to_string());
    }

    #[test]
    fn unknown_dtype_falls_back_to_metadata_for_dirs_files_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("subdir");
        let file = dir.path().join("file.bin");
        fs::create_dir_all(&sub).unwrap();
        fs::write(&file, b"abc").unwrap();

        let dir_res = resolve_entry(EntryHint::Unknown, || fs::symlink_metadata(&sub)).unwrap();
        assert!(matches!(dir_res, ResolvedEntry::Dir(Some(m)) if m.is_dir()));

        let file_res = resolve_entry(EntryHint::Unknown, || fs::symlink_metadata(&file)).unwrap();
        assert!(matches!(file_res, ResolvedEntry::File(Some(m)) if m.is_file()));

        #[cfg(unix)]
        {
            let link = dir.path().join("link_to_sub");
            std::os::unix::fs::symlink(&sub, &link).unwrap();
            let link_res =
                resolve_entry(EntryHint::Unknown, || fs::symlink_metadata(&link)).unwrap();
            assert!(matches!(link_res, ResolvedEntry::Skip));
        }

        let err_res = resolve_entry(EntryHint::Unknown, || {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        assert!(err_res.is_err());
    }
}

# SynDirStat Rust Workspace & Milestone 1 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the `v1.2.0` Go backend with a `< 150 MB` RSS static-`musl` Rust Cargo workspace (`syndirstat-core`, `syndirstatd`, `syndirstat-tui`), relocate `frontend/` to `web/`, and ship Milestone 1: rotational-aware `FIEMAP` LBA scheduling, DSM Load Governor, Tier 5 DSM Bloat Radar, Tier 1 Exact + Whole-Folder Rollup deduplication, and the Btrfs-aware Remediation Engine (`FIDEDUPERange` reflink, `#recycle` quarantine, Keep-Rule DSL, and audit journal).

**Architecture:** `syndirstat-core` owns the flat `u32`-indexed arena tree, OS syscall abstraction traits (`ExtentProvider`, `ReflinkProvider`, rotational pool discovery), SQLite `WAL` store, rotational LBA reader scheduler, Tier 5 bloat attribution, Tier 1 progressive hasher (`xxHash3` -> `BLAKE3` + two-pass folder rollup), and remediation engine. `syndirstatd` wraps `syndirstat-core` in an Axum HTTP + SSE server with embedded `web/dist` assets, same-origin/PBKDF2 auth, `notify` cache invalidation, and background scheduler; `syndirstat-tui` exposes a `--dry-run`-by-default CLI ahead of Milestone 2's interactive `Ratatui` interface.

**Tech Stack:** Rust stable (`edition = "2024"` / `1.85+`), `cargo-zigbuild` (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`), `cargo-deny`, `axum`, `tokio`, `rusqlite` (`bundled`), `blake3`, `xxhash-rust` (`xxh3`), `sha2`, `rayon`, `flate2`, `xattr`, `notify`, `clap`, React 18 + TypeScript + Vite + D3.js (`web/`).

**Spec:** `docs/superpowers/specs/2026-12-02-rust-workspace-milestone-1-design.md`

## Global Constraints

- Binary targets: static `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` plus native host binary (`cargo clippy --workspace --all-targets -- -D warnings` = 0 warnings).
- Memory budget: baseline `syndirstatd` RSS `< 150 MB`; scan trees use contiguous `ArenaNode` (`<= 56` bytes/node) + `StringArena` with bounded `128 KiB` streaming hash buffers and `16 MiB` `FIDEDUPERange` chunks.
- Rotational anti-thrash invariant: pools with `is_rotational == true` use **strictly 1 sequential reader thread per pool** sorted by `(first_lba, ino)`; `rayon` parallel reads run only when `is_rotational == false`.
- Local-only DB invariant: SQLite `WAL` startup rejects `NFS`, `SMB`/`SMB2`, `CIFS`, and `webdav` mounts via `statfs`.
- Data safety invariants: all `/volume*/@*` and `#snapshot` paths are hard-excluded from Tier 1 deduplication and hard-blocked from remediation; `dry_run` defaults to `true`; permanent `delete` requires `confirm_permanent = true`; every remediated group must retain `>= 1` existing, readable, unselected copy on disk.
- License hygiene: permissive crates only (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `MPL-2.0`, `BSL-1.0`, `CC0-1.0`, `Zlib`, `Unicode-3.0`), enforced via `cargo deny check licenses`.
- Ecosystem UI & copy rules: `milkweed.app` green accent (`#74c69d` / `#0c1f17` dark, `#2d6a4f` / `#ffffff` light); short, plain sentences without hype or filler; never touch `/Users/cwm/Documents/dev/cwmoriarty/README.md`.

## Review Focus

1. **Non-UTF8 POSIX filenames on NAS shares**: Legacy SMB/AFP uploads containing invalid UTF-8 bytes in `OsStr` must traverse and stat losslessly on disk while rendering with U+FFFD (`to_string_lossy`) in JSON/CSV without panicking or dropping parent directories (tested in Task 2).
2. **Concurrent file mutation mid-hash**: Files whose `fstat(fd)` byte length or `mtime` changes between scan discovery and Stage 3 hashing must be skipped instead of writing a corrupt digest into `file_hashes` or `xattr` (tested in Task 4).
3. **Repeated `#recycle` filename collisions within the same second**: Moving two copies of `sub/report.pdf` (or recycling again in the same Unix second) into `<share>/#recycle/sub/report.pdf` must append `.<unix_ts>` then `.<unix_ts>.1` without overwriting any prior recycled file (tested in Task 5).
4. **Cross-filesystem (`EXDEV`) `reflink` and `hardlink` requests**: Selecting keeper on `/volume1` and target on `/volume2` must mark that target ineligible (`0` physical freed, clear reason) in `plan_remediation` and record a skipped/error journal row in `execute_remediation` without aborting valid items in the batch (tested in Task 5).
5. **All-protected and all-`#recycle` duplicate groups**: Groups where 100% of copies sit under `protected_roots` must auto-select `0` targets, and groups where 100% of copies sit inside `#recycle` (`include_recycle = true`) must still keep `1` unselected keeper so `unselected_valid_count >= 1` never breaks (tested in Task 5).

---

### Task 1: Rust Toolchain, Cargo Workspace, `deny.toml` & Platform Syscall Layer

**Files:**
- Create: `Cargo.toml`
- Create: `deny.toml`
- Create: `crates/syndirstat-core/Cargo.toml`
- Create: `crates/syndirstat-core/src/lib.rs`
- Create: `crates/syndirstat-core/src/platform.rs`
- Create: `crates/syndirstatd/Cargo.toml`
- Create: `crates/syndirstatd/src/main.rs`
- Create: `crates/syndirstat-tui/Cargo.toml`
- Create: `crates/syndirstat-tui/src/main.rs`
- Modify: `.gitignore`

**Interfaces:**
- Produces in `syndirstat_core::platform`:
  - `pub type PoolId = u64;`
  - `pub struct PoolInfo { pub id: PoolId, pub mount_path: String, pub fs_type: String, pub is_rotational: bool }`
  - `pub struct ExtentSummary { pub first_lba: u64, pub physical_non_shared: u64, pub shared_bytes: u64, pub extent_digest: Option<[u8; 16]> }`
  - `pub trait PlatformOps: Send + Sync { fn pool_for_dev(&self, dev: u64, path: &Path) -> PoolInfo; fn inspect_extents(&self, path: &Path, logical_size: u64) -> io::Result<ExtentSummary>; fn dedupe_extents(&self, keeper: &Path, target: &Path, len: u64) -> io::Result<u64>; fn mount_points(&self) -> HashSet<PathBuf>; }`
  - `pub struct RealPlatform` (Linux: `/proc/mounts`, `/sys/dev/block/<maj>:<min>/slaves/*/queue/rotational`, `FS_IOC_FIEMAP = 0xC020660B`, `FIDEDUPERange = 0xC0189436` in `16 MiB` windows; macOS: POSIX fallback)
  - `pub struct MockPlatform` (configurable rotational map, per-path `ExtentSummary`, and recorded reflink calls for unit tests)
  - `pub fn ensure_local_db_dir(dir: &Path) -> Result<(), String>` (`statfs` check rejecting `NFS_SUPER_MAGIC = 0x6969`, `SMB_SUPER_MAGIC = 0x517B`, `SMB2_MAGIC_NUMBER = 0xFE534D42`, `CIFS_MAGIC_NUMBER = 0xFF534D42` on Linux; `nfs`, `smbfs`, `cifs`, `webdav` on macOS)

- [ ] **Step 1: Install Rust toolchain, musl targets, `zig`, `cargo-zigbuild`, and `cargo-deny`**

Run:
```bash
brew install rustup zig
rustup-init -y --default-toolchain stable --profile minimal --component clippy,rustfmt
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo install cargo-zigbuild cargo-deny --locked
```
Expected: `rustc --version`, `cargo zigbuild --version`, and `cargo deny --version` exit `0`.

- [ ] **Step 2: Scaffold Cargo workspace, `deny.toml`, crate manifests, and failing platform tests**

Create root `Cargo.toml` (`resolver = "2"`, members `["crates/syndirstat-core", "crates/syndirstatd", "crates/syndirstat-tui"]`), `deny.toml` allowing only permissive licenses, minimal `main.rs` stubs in `syndirstatd` and `syndirstat-tui`, and unit tests in `crates/syndirstat-core/src/platform.rs`:
```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_network_fstype_names() {
        assert!(is_network_fstype_name("nfs"));
        assert!(is_network_fstype_name("smbfs"));
        assert!(is_network_fstype_name("cifs"));
        assert!(!is_network_fstype_name("apfs"));
        assert!(!is_network_fstype_name("btrfs"));
    }

    #[test]
    fn ensure_local_db_dir_accepts_tempdir() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ensure_local_db_dir(dir.path()).is_ok());
    }

    #[test]
    fn linux_mounts_parser_unescapes_octal_spaces() {
        let sample = "/dev/mapper/cachedev_0 /volume1 btrfs rw,relatime,compress=zstd:1 0 0\n\
                      /dev/sdr1 /volumeUSB1/usb\\040share ext4 rw 0 0\n";
        let mounts = parse_proc_mounts(sample);
        assert!(mounts.contains_key(Path::new("/volume1")));
        assert!(mounts.contains_key(Path::new("/volumeUSB1/usb share")));
    }

    #[test]
    fn mock_platform_reports_configured_extents_and_rotational() {
        let mock = MockPlatform::default().with_rotational(42, true);
        assert!(mock.pool_for_dev(42, Path::new("/volume1")).is_rotational);
    }
}
```

- [ ] **Step 3: Run test to verify compilation/test failure before implementation**

Run: `cargo test -p syndirstat-core`
Expected: FAIL (unimplemented functions in `platform.rs`).

- [ ] **Step 4: Implement `platform.rs` (`RealPlatform`, `MockPlatform`, `parse_proc_mounts`, Linux `FIEMAP` + `FIDEDUPERange` + `/sys/dev/block` slave walk, and `ensure_local_db_dir`)**

Keep `unsafe` blocks isolated strictly to `libc::statfs`, `libc::ioctl(fd, FS_IOC_FIEMAP, ...)`, and `libc::ioctl(src_fd, FIDEDUPERange, ...)` under `#[cfg(target_os = "linux")]` with bounds-checked `#[repr(C)]` structs (`Fiemap`, `FiemapExtent`, `FileDedupeRange`, `FileDedupeRangeInfo`). Update `.gitignore` to ignore `/target`.

- [ ] **Step 5: Verify tests, `clippy`, and `cargo deny`**

Run: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && cargo deny check licenses`
Expected: PASS with 0 warnings and 0 license violations.

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml Cargo.lock deny.toml .gitignore crates/
git commit -m "feat(core): scaffold Rust workspace and platform ioctl/mount layer"
```

---

### Task 2: Flat Arena Tree, Volume Discovery, Scanner & Tier 5 DSM Bloat Radar

**Files:**
- Create: `crates/syndirstat-core/src/models.rs`
- Create: `crates/syndirstat-core/src/tree.rs`
- Create: `crates/syndirstat-core/src/bloat.rs`
- Create: `crates/syndirstat-core/src/volumes.rs`
- Create: `crates/syndirstat-core/src/scanner.rs`
- Create: `crates/syndirstat-core/src/tree_json.rs`
- Modify: `crates/syndirstat-core/src/lib.rs`

**Interfaces:**
- Consumes: `PlatformOps`, `RealPlatform`, `MockPlatform` from `platform`.
- Produces:
  - `models`: `VolumeInfo`, `SharedFolder`, `ExtensionStat`, `AccessError`, `BtrfsInfo`, `ShareSize`, `BloatCategory` (`SynologyDrive`, `RecycleBin`, `SynoMetadata`, `Docker`, `Snapshots`), `BloatEntry { category, logical_bytes, allocated_bytes, file_count, paths: Vec<String> }`, `BloatReport { entries: Vec<BloatEntry>, stale_bytes: u64, stale_files: u64, stale_access_days: u32 }`, `ScanOptions { skip_snapshots: bool, one_filesystem: bool, scan_dsm_internals: bool, stale_access_days: u32, exclude_patterns: Vec<String>, estimated_bytes: u64 }`, `ScanProgress`, `ScanSnapshot` (holding `Arc<ScanTree>`).
  - `tree`: `NodeId(pub u32)`, `ArenaNode` (`<= 56` bytes, static size assertion!), `ScanTree` (`root_id()`, `node(id)`, `name_bytes(id)`, `name_lossy(id)`, `children(id)`, `node_os_path(id, root: &Path) -> PathBuf`).
  - `scanner::Scanner`: `new(platform: Arc<dyn PlatformOps>)`, `scan_path(&self, root: &Path, opts: ScanOptions) -> Result<ScanSnapshot, ScanError>`, `cancel(&self)`, `status(&self) -> ScanProgress`, `subscribe(&self) -> broadcast::Receiver<ScanProgress>`.
  - `tree_json::write_snapshot_json(w: impl Write, snap: &ScanSnapshot, max_children: usize, include_paths: bool) -> io::Result<()>` and `read_tree_gzip` / `write_tree_gzip`.

- [ ] **Step 1: Write failing tests for arena size budget, hardlink dedupe, Btrfs subvolume traversal, DSM Bloat Radar, and non-UTF8 filenames**

Add unit tests in `tree.rs` and `scanner.rs`:
- `assert!(std::mem::size_of::<ArenaNode>() <= 56);`
- Scanning a temp tree with `@synologydrive/chunk.bin`, `#recycle/old.mkv`, `@eaDir/thumb.jpg`, `@docker/overlay2/layer.tar`, `#snapshot/snap1/dup.bin` (`skip_snapshots: true, scan_dsm_internals: true`), a 400-day-old file, a hardlinked pair, a symlink pointing outside root, and an excluded `node_modules` dir:
  - Active `total_bytes` excludes `#snapshot` and `node_modules`, counts hardlink physical blocks once (`hardlink_saved_bytes > 0`), ignores the external symlink, and populates `BloatReport` with exact `@synologydrive`, `#recycle`, `@eaDir`, `@docker`, and `stale_bytes` totals.
- *(Review Focus #1 — Unix only `#[cfg(unix)]`)* Create a file using `OsStr::from_bytes(b"bad_\xff_name.bin")`, scan the directory, serialize via `write_snapshot_json`, and assert valid UTF-8 JSON containing `"bad_\u{fffd}_name.bin"` while `tree.node_os_path(...)` retains exact raw `0xff` byte for `fs::metadata`.

- [ ] **Step 2: Run test to verify failure**

Run: `cargo test -p syndirstat-core`
Expected: FAIL (missing modules/types).

- [ ] **Step 3: Implement `models.rs`, `tree.rs`, `bloat.rs`, `volumes.rs`, `scanner.rs`, and `tree_json.rs`**

Use bounded worker threads (`4..8`) during directory `read_dir` collection into per-worker subtrees, merge into a single contiguous `ScanTree` arena, run bottom-up size/file/bloat aggregation + descending child sort, and emit JSON matching the `v1.2.0` schema (`id`, `created_at`, `volume_path`, `root_path`, `total_bytes`, `total_allocated`, `total_files`, `total_dirs`, `duration_secs`, `recycle_bytes`, `syno_meta_bytes`, `hardlink_saved_bytes`, `inaccessible_dirs`, `access_errors`, `extensions`, `volume_info`, `btrfs_info`, `bloat_report`, `root`) with `[aggregate]` tail folding when `max_children > 0`.

- [ ] **Step 4: Run tests and `clippy`**

Run: `cargo test -p syndirstat-core && cargo clippy -p syndirstat-core --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/syndirstat-core/
git commit -m "feat(core): add ArenaNode scanner, DSM Bloat Radar, and streaming tree JSON"
```

---

### Task 3: SQLite WAL Store, Lockstep Diff, Schedules, Hash Cache & Audit Journal

**Files:**
- Create: `crates/syndirstat-core/src/db.rs`
- Create: `crates/syndirstat-core/src/diff.rs`
- Modify: `crates/syndirstat-core/src/models.rs`
- Modify: `crates/syndirstat-core/src/lib.rs`

**Interfaces:**
- Consumes: `ensure_local_db_dir`, `ScanSnapshot`, `ScanTree`, `BloatReport`.
- Produces in `syndirstat_core::db`:
  - `pub struct Database` (`new(data_dir: &Path) -> Result<Self, DbError>`, `new_unchecked_for_test`)
  - Snapshot CRUD: `save_snapshot`, `get_snapshot`, `list_snapshots(limit)` (returning `SnapshotSummary` with `top_children: Vec<ShareSize>`), `latest_snapshot_for_root`, `delete_snapshot`, `prune_retention(days, max_count)`, `compare_snapshots(base_id, target_id) -> ComparisonResult` (`DiffTopK = 500` + exact counts).
  - Schedules, Settings & KV: `list_schedules`, `get_schedule`, `save_schedule`, `delete_schedule`, `get_settings`, `save_settings`, `get_kv`, `set_kv`, `delete_kv`.
  - Fingerprint Cache: `get_cached_hash(path, size, mtime_sec, mtime_nsec, algo) -> Option<String>`, `put_cached_hashes(&[(CachedHashRow)])`, `invalidate_path_prefix(prefix: &str)`.
  - Remediation Journal: `append_journal(&JournalEntry)`, `list_journal(limit: usize) -> Vec<JournalEntry>`.

- [ ] **Step 1: Write failing persistence, schema backward-compatibility, lockstep diff, cache invalidation, and journal tests**

Test in `db.rs` and `diff.rs`:
- Round-trip `save_snapshot` -> `get_snapshot` preserves `ScanTree` nodes, `BloatReport`, `top_children`, and `extensions`; `delete_snapshot` removes row; `prune_retention` keeps newest `max_count`.
- `compare_snapshots` detects created, deleted, modified, file-to-dir flip, and exact counts when changes exceed `500`.
- `put_cached_hashes` hits when `(size, mtime_sec, mtime_nsec, algo)` match, misses when `mtime_nsec` changes, and `invalidate_path_prefix("/vol/a")` clears `/vol/a/file.bin` while keeping `/vol/ab/file.bin`.
- `append_journal` and `list_journal` persist audit records in reverse chronological order.

- [ ] **Step 2: Run test to verify failure**

Run: `cargo test -p syndirstat-core db`
Expected: FAIL.

- [ ] **Step 3: Implement `db.rs` and `diff.rs`**

Keep table names and columns backward-compatible with `v1.2.0` (`snapshots`, `settings`, `schedules`) while adding `file_hashes` and `remediation_journal` via `CREATE TABLE IF NOT EXISTS`. Stream gzipped arena serialization outside the SQLite `Mutex<Connection>`.

- [ ] **Step 4: Run tests and `clippy`**

Run: `cargo test -p syndirstat-core && cargo clippy -p syndirstat-core --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/syndirstat-core/
git commit -m "feat(core): add SQLite WAL store, lockstep diff, hash cache, and journal"
```

---

### Task 4: Rotational Anti-Thrash Scheduler, Load Governor & Tier 1 Exact + Whole-Folder Rollup

**Files:**
- Create: `crates/syndirstat-core/src/governor.rs`
- Create: `crates/syndirstat-core/src/io_sched.rs`
- Create: `crates/syndirstat-core/src/dedupe.rs`
- Modify: `crates/syndirstat-core/src/models.rs`
- Modify: `crates/syndirstat-core/src/lib.rs`

**Interfaces:**
- Consumes: `PlatformOps`, `ScanSnapshot`, `ScanTree`, `Database`.
- Produces:
  - `governor::LoadGovernor`: `apply_worker_priority()`, `pace(&self)` (reads `/proc/stat` `iowait` on Linux; sleeps `0..50 ms` when `iowait > 25%`).
  - `io_sched::IoScheduler`: `execute_reads<T, F>(&self, items: Vec<ScheduledFile>, op: F) -> Result<Vec<T>, Cancelled>` — groups by `PoolId`; for `is_rotational == true`, queries `first_lba`, sorts ascending by `(first_lba, ino)`, and executes strictly sequentially on 1 thread; for `is_rotational == false`, sorts by `ino` and runs on bounded `rayon` pool.
  - `dedupe`:
    - `HashAlgo` (`Xxh3`, `Blake3`, `Sha256`)
    - `ExactDedupeParams { scope_path: Option<String>, min_size: u64, hash_algo: HashAlgo, ignore_eadir: bool, include_recycle: bool, detect_shared_extents: bool, xattr_cache: bool }` (defaults matching Spec 4.6)
    - `DedupeGroupKind` (`File`, `Folder`)
    - `DuplicateItem { path: String, name: String, size: u64, allocated: u64, mtime: i64, dev: u64, ino: u64, shared_extents: bool, in_recycle: bool, is_keeper: bool, locked_keeper: bool }`
    - `DuplicateGroup { id: String, kind: DedupeGroupKind, hash: String, size: u64, reclaimable_bytes: u64, physical_reclaimable_bytes: u64, already_reflinked: bool, items: Vec<DuplicateItem> }`
    - `DuplicateReport`, `DedupeProgress`
    - `pub fn find_exact_duplicates(cancel: &AtomicBool, snap: &ScanSnapshot, params: &ExactDedupeParams, db: Option<&Database>, platform: &dyn PlatformOps, on_progress: impl Fn(DedupeProgress) + Send + Sync) -> Result<DuplicateReport, String>`

- [ ] **Step 1: Write failing tests for LBA single-thread order, `/volume*/@*` exclusion, shared-extent tagging, concurrent mutation skip, `xattr` cache, and sidecar-safe Whole-Folder Rollup**

Add tests in `io_sched.rs` and `dedupe.rs`:
- **Rotational LBA invariant**: Configure `MockPlatform` with `rotational = true` and out-of-order LBAs (`fileC = 100`, `fileA = 500`, `fileB = 250`). Record `(thread_id, path)` inside `op`; assert all 3 calls ran on `1` single `ThreadId` in exact order `[fileC, fileB, fileA]`.
- **DSM isolation**: Files inside `/volume1/@docker/...`, `/volume1/@synologydrive/...`, `#snapshot/...`, and `#recycle/...` (when `include_recycle = false`) are excluded from `DuplicateReport`.
- **Shared extents**: Two identical files whose `MockPlatform` `extent_digest` matches and `shared_bytes == size` set `already_reflinked = true` and `physical_reclaimable_bytes = 0`.
- *(Review Focus #2 — Mid-hash file mutation)*: Modify/append to a candidate file after `scan_path` but before `find_exact_duplicates`; assert it is skipped rather than grouped with its former twin or cached under the old size.
- **Sidecar-safe Whole-Folder Rollup**:
  - Folder `albumA/` (`track.flac` `128 KiB`, `info.nfo` `500 B`, `@eaDir/thumb.jpg`) and `albumB/` (`track.flac` `128 KiB`, `info.nfo` `500 B`) with `min_size = 65536`: rolls up into a single `kind: Folder` group and suppresses `track.flac` from loose `kind: File` groups!
  - Folder `albumC/` with identical `track.flac` (`128 KiB`) but *different* `info.nfo` (`500 B`): does **not** roll up `albumC` as an identical folder (emits `track.flac` as a loose file duplicate instead so `albumC/info.nfo` is never lost!).

- [ ] **Step 2: Run test to verify failure**

Run: `cargo test -p syndirstat-core dedupe`
Expected: FAIL.

- [ ] **Step 3: Implement `governor.rs`, `io_sched.rs`, and `dedupe.rs`**

Use `xxhash_rust::xxh3::xxh3_128` on `4096`-byte head + `4096`-byte tail, streaming `128 KiB` `blake3` / `xxh3` / `sha2::Sha256` on surviving collisions, `f.metadata()` size/mtime verification on the open file handle before accepting a hash, `xattr` read/write (`user.syndirstat.blake3` = `v1:<size>:<mtime_sec>:<mtime_nsec>:<hex>`), and Spec 4.6's two-pass structural -> small-sidecar verification Whole-Folder Rollup.

- [ ] **Step 4: Run tests and `clippy`**

Run: `cargo test -p syndirstat-core && cargo clippy -p syndirstat-core --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/syndirstat-core/
git commit -m "feat(core): add rotational LBA scheduler, progressive hasher, and folder rollup"
```

---

### Task 5: Deterministic Keep-Rule DSL, Btrfs Remediation Engine & `syndirstat-tui` CLI

**Files:**
- Create: `crates/syndirstat-core/src/remediate.rs`
- Modify: `crates/syndirstat-core/src/lib.rs`
- Modify: `crates/syndirstat-tui/Cargo.toml`
- Modify: `crates/syndirstat-tui/src/main.rs`

**Interfaces:**
- Consumes: `PlatformOps`, `Database`, `DuplicateReport`, `DuplicateGroup`, `JournalEntry`.
- Produces in `syndirstat_core::remediate`:
  - `TimePref` (`Oldest`, `Newest`), `KeepPolicy { preferred_roots: Vec<String>, protected_roots: Vec<String>, time_pref: TimePref, prefer_clean_paths: bool }`
  - `RemediationAction` (`Recycle`, `Reflink`, `Hardlink`, `Delete`)
  - `RemediationOp { group_id: String, keeper_path: String, target_paths: Vec<String> }`
  - `RemediationRequest { action: RemediationAction, dry_run: bool, confirm_permanent: bool, create_recycle_if_missing: bool, scan_root: String, operations: Vec<RemediationOp> }`
  - `RemediationPlan { action: RemediationAction, apparent_bytes: u64, physical_freed_bytes: u64, pinned_bytes: u64, eligible_count: usize, warnings: Vec<String>, items: Vec<PlannedItem> }`
  - `RemediationOutcome { dry_run: bool, succeeded: usize, failed: usize, apparent_bytes: u64, physical_freed_bytes: u64, results: Vec<ItemOutcome> }`
  - `pub fn apply_keep_policy(report: &mut DuplicateReport, policy: &KeepPolicy)`
  - `pub fn plan_remediation(req: &RemediationRequest, platform: &dyn PlatformOps) -> Result<RemediationPlan, String>`
  - `pub fn execute_remediation(req: &RemediationRequest, platform: &dyn PlatformOps, db: Option<&Database>) -> Result<RemediationOutcome, String>`

- [ ] **Step 1: Write failing tests covering Keep-Rule ranking, invariants, `#recycle` collisions, `EXDEV`, folder `reflink`/`hardlink`, and `dry_run`**

Add tests in `remediate.rs`:
- **Priority tuple**: `/volume1/photo/IMG_1.jpg` beats `/volume1/Downloads/IMG_1 (1).jpg`; live path always beats `/volume1/photo/#recycle/IMG_1.jpg` even when recycled copy has older `mtime`.
- *(Review Focus #5)*: Group where all copies are under `protected_roots` marks all items `locked_keeper = true` and selects `0` targets; group where all copies are inside `#recycle` retains `1` unselected keeper.
- **Invariant enforcement**: Passing an `operations` entry where `target_paths` includes `keeper_path` or where `keeper_path` was deleted from disk returns `Err`; passing any path under `/volume1/@docker` or `/volume1/share/#snapshot` returns `Err`; `Delete` with `confirm_permanent = false` returns `Err`.
- `dry_run = true` records `dry_run` journal entries and leaves all files on disk untouched.
- *(Review Focus #3 — `#recycle` collision)*: Recycling two copies that resolve to the same relative path inside `#recycle` within the same second preserves both files (`report.pdf` and `report.pdf.<ts>` / `.<ts>.1`).
- *(Review Focus #4 — Cross-device `EXDEV`)*: `Hardlink` / `Reflink` across distinct `st_dev` marks target ineligible in `plan_remediation` (`physical_freed_bytes = 0` for that item) and skips cleanly without failing valid same-mount ops.
- **Folder `Reflink` & `Hardlink`**: On a `kind: Folder` duplicate pair (`dirA/sub/f.bin`, `dirB/sub/f.bin`), `Reflink` invokes `MockPlatform::dedupe_extents` per matching relative file and keeps both directory trees intact.

- [ ] **Step 2: Run test to verify failure**

Run: `cargo test -p syndirstat-core remediate`
Expected: FAIL.

- [ ] **Step 3: Implement `remediate.rs` and `syndirstat-tui/src/main.rs` CLI**

Implement `remediate.rs` following Spec 4.7, plus `clap` subcommands in `syndirstat-tui`:
- `syndirstat-tui scan <path>`
- `syndirstat-tui dedupe <path> [--min-size 65536] [--algo blake3] [--remediate recycle|reflink|hardlink] [--execute]` (strictly `dry_run = true` unless `--execute` is passed).

- [ ] **Step 4: Run tests and `clippy`**

Run: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/syndirstat-core/ crates/syndirstat-tui/
git commit -m "feat(core,tui): add KeepPolicy DSL, Btrfs remediation engine, and dry-run CLI"
```

---

### Task 6: Axum HTTP + SSE Daemon (`syndirstatd`), Auth, Scheduler, Alerts & Watcher

**Files:**
- Modify: `crates/syndirstatd/Cargo.toml`
- Create: `crates/syndirstatd/src/auth.rs`
- Create: `crates/syndirstatd/src/alerts.rs`
- Create: `crates/syndirstatd/src/scheduler.rs`
- Create: `crates/syndirstatd/src/watcher.rs`
- Create: `crates/syndirstatd/src/server.rs`
- Modify: `crates/syndirstatd/src/main.rs`

**Interfaces:**
- Consumes: `syndirstat_core::*`.
- Produces: `syndirstatd` binary (`--host 0.0.0.0`, `--port 8742`, `--data-dir <path>`, `--version`) serving all Spec 4.8 routes with same-origin CSRF enforcement, optional PBKDF2-SHA256 (`100,000` iter) signed `HttpOnly` cookie auth + brute-force lockout, gzip compression, weak `ETag` (`304`), `notify` watcher invalidating `Database::invalidate_path_prefix`, and embedded `web/dist` static assets.

- [ ] **Step 1: Write failing HTTP integration tests in `crates/syndirstatd/src/server.rs`**

Test via `tower::ServiceExt::oneshot`:
- Cross-origin `POST /api/scan` (`Origin: https://evil.example`) -> `403`.
- Auth flow: `/api/auth/status` -> set password -> unauthenticated `/api/volumes` returns `401 {"error":"auth_required"}` -> `/api/auth/login` sets cookie -> authenticated requests succeed -> remove password.
- Scan + `ETag` `304` on `/api/scan/latest` + `/api/bloat` + `/api/history/compare`.
- Full Milestone 1 dedupe & remediation API cycle: `POST /api/duplicates` -> `POST /api/duplicates/rank` -> `POST /api/remediate/plan` -> `POST /api/remediate/execute` (`recycle` with `dry_run: true`, then `dry_run: false`) -> `GET /api/remediate/journal` shows recorded entries.
- Webhook test endpoint `/api/alerts/test` posts Slack/Discord-compatible JSON to a local mock listener.

- [ ] **Step 2: Run test to verify failure**

Run: `cargo test -p syndirstatd`
Expected: FAIL.

- [ ] **Step 3: Implement `auth.rs`, `alerts.rs`, `scheduler.rs`, `watcher.rs`, `server.rs`, and `main.rs`, and remove legacy `backend/`**

Once `cargo test -p syndirstatd` passes, remove the superseded Go `backend/` directory (`git rm -rf backend`) so there is one source of truth.

- [ ] **Step 4: Run workspace tests and `clippy`**

Run: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add -A crates/syndirstatd/ backend/
git commit -m "feat(daemon): implement syndirstatd Axum server and retire Go backend"
```

---

### Task 7: Relocate `frontend/` -> `web/` & Build File-Class Treemap, Bloat Radar & Remediation UI

**Files:**
- Move: `frontend/` -> `web/`
- Modify: `web/src/types/index.ts`
- Modify: `web/src/api/client.ts`
- Modify: `web/src/App.tsx`
- Modify: `web/src/components/TreemapView.tsx`
- Modify: `web/src/components/Overview.tsx`
- Modify: `web/src/components/DuplicatesView.tsx`
- Create: `web/src/components/RemediationDrawer.tsx`
- Modify: `web/src/index.css`

**Interfaces:**
- Consumes: Spec 4.8 JSON & SSE endpoints from `syndirstatd`.
- Produces: Compiled `web/dist` embedded into `syndirstatd`.

- [ ] **Step 1: Move `frontend/` -> `web/` and update TypeScript types & API client**

Run `git mv frontend web` and add `BloatReport`, `ExactDedupeParams`, `KeepPolicy`, `RemediationPlan`, `RemediationOutcome`, `JournalEntry`, `subscribeDedupeEvents`, `cancelDedupe`, `rankDuplicates`, `planRemediation`, `executeRemediation`, and `fetchRemediationJournal` in `web/src/types/index.ts` and `web/src/api/client.ts`.

- [ ] **Step 2: Add File-Class coloring & Subtree Dedupe handoff in `TreemapView.tsx`, and DSM Bloat Radar in `Overview.tsx`**

- `TreemapView.tsx`: Add `<option value="class">By file class</option>` (`Video`, `Image`, `Archive`, `Audio`, `DSM System`, `Other`) and a **Find duplicates here** button in the selected-node footer that navigates to `Duplicates` with `scopePath` set to the selected folder.
- `Overview.tsx`: Upgrade the NAS accounting card into **DSM Bloat Radar** displaying logical vs. allocated bytes for `@synologydrive`, `#recycle`, `@eaDir`, `@docker`, `#snapshot`, and stale files (`> 365 days`).

- [ ] **Step 3: Build Tier 1 + Whole-Folder Rollup `DuplicatesView.tsx` and `RemediationDrawer.tsx`**

- Parameter bar: optional `Scope` badge (clearable), `Min size` (`Any`, `64 KB` default, `1 MB`, `10 MB`, `100 MB`), `Hash` (`BLAKE3`, `xxHash3`, `SHA-256`), `Ignore @eaDir` toggle, `Shared extents` toggle, `xattr cache` toggle, **Scan duplicates** / **Stop** button, and live SSE stage/pool-mode progress bar.
- Keep-Rule bar: `Oldest` / `Newest` selector, `Preferred roots` & `Protected roots` inputs, **Auto-select** button, and **Audit log** button.
- Group cards: distinct `Folder` vs `File` badges, `Shared Btrfs extents` badge when `already_reflinked` is true, checkboxes preventing unchecking the last valid keeper in any group.
- `RemediationDrawer.tsx`: sticky bottom/side drawer when `>= 1` target is selected, live dry-run call to `/api/remediate/plan` showing **Apparent saved** vs **Physical freed** (plus pinned-extent notice), action selector (`Move to #recycle` default, `Reflink Btrfs extents`, `Replace with hardlink`, `Permanent delete` with explicit double confirmation checkbox), **Dry run** preview button, and **Execute** button. Keep all copy short and plain (`GEMINI.md`).

- [ ] **Step 4: Build `web/` and verify 0 TypeScript or Rust embed errors**

Run: `cd web && npm ci && npm run build && cd .. && cargo test --workspace`
Expected: `tsc && vite build` exits `0` and `syndirstatd` embeds `web/dist` cleanly.

- [ ] **Step 5: Commit**

```bash
git add -A web/ crates/
git commit -m "feat(web): move UI to web/ and add Bloat Radar, folder rollup, and Remediation Drawer"
```

---

### Task 8: `musl` Cross-Compilation, Docker Compose, DSM 7 SPK, CI & Live Browser Verification

**Files:**
- Create: `packaging/Dockerfile`
- Create: `packaging/docker-compose.yml`
- Modify: `packaging/INFO.template`
- Modify: `scripts/build.sh`
- Modify: `scripts/package.sh`
- Modify: `scripts/update-repo.sh`
- Modify: `publish-to-github.sh`
- Modify: `cloudflare-worker/worker.js`
- Modify: `README.md`
- Modify: `docs/architecture.md`

**Interfaces:**
- Consumes: Workspace crates (`syndirstatd`, `syndirstat-tui`) and `web/dist`.
- Produces: Static `musl` Linux binaries (`build/bin/syndirstat-amd64`, `build/bin/syndirstat-arm64`), host binary (`build/bin/syndirstat-local`), `syn-dirstat-{x86_64,arm64,all}-2.0.0.spk` (`version="2.0.0-0001"`), `packaging/docker-compose.yml`, and updated CI workflow.

- [ ] **Step 1: Add `packaging/Dockerfile`, `packaging/docker-compose.yml`, and update `scripts/build.sh`, `package.sh`, `update-repo.sh`, and `publish-to-github.sh` for Rust `2.0.0`**

- `scripts/build.sh`: builds `web` (`npm run build`), runs `cargo zigbuild --release -p syndirstatd --target x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, plus host `cargo build --release -p syndirstatd -p syndirstat-tui`, copying stripped binaries to `build/bin/`.
- `packaging/docker-compose.yml`: mounts `/volume1:/volume1`, `./data/index:/data/index`, optional `/dev/dri:/dev/dri`, port `8742:8742`, `--data-dir /data/index`.
- `publish-to-github.sh`: add `--exclude '/target'` and `--exclude '/web/dist'`, and update `/Users/cwm/Documents/dev/cwmoriarty/.github/workflows/syndirstat-build.yml` to install stable Rust + `zig` + `cargo-zigbuild` instead of Go so GitHub Actions CI validates `cargo test --workspace` and SPK packaging on push.

- [ ] **Step 2: Run full pre-merge checklist (`test`, `clippy`, `deny`, `musl` cross-build, SPK assembly, RSS check)**

Run:
```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check licenses
./scripts/build.sh
./scripts/package.sh
./scripts/update-repo.sh
```
Expected: All commands exit `0`; `file build/bin/syndirstat-amd64` and `syndirstat-arm64` report `statically linked` ELF executables; SPKs are valid `POSIX tar archive (GNU)`.

- [ ] **Step 3: Run live end-to-end browser & RSS verification**

Start `build/bin/syndirstat-local --host 127.0.0.1 --port 18742 --data-dir /tmp/syndirstat-m1-data` against a test fixture containing duplicate folders (with sidecars + `@eaDir`), loose duplicate files, `#recycle` & `@docker` bloat, and protected roots:
- Verify daemon RSS (`ps -o rss= -p <pid>`) is well under `150 MB` (`< 153600` KB).
- Verify in the live browser (0 console errors): Overview Disk Utility capacity bar + **DSM Bloat Radar**, Treemap **By file class** + **Find duplicates here** handoff, **Duplicates** Whole-Folder Rollup + Keep-Rule auto-select + **Remediation Drawer** (`Dry run` preview + live `Move to #recycle` execution + **Audit log** verification), History, and Settings.

- [ ] **Step 4: Commit Milestone 1 release**

```bash
git add -A
git commit -m "Release v2.0.0 (Milestone 1): Rust workspace, rotational LBA dedupe, Bloat Radar, and Btrfs remediation"
```

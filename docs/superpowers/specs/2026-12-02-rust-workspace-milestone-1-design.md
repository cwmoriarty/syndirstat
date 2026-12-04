# SynDirStat Rust Workspace & Milestone 1 Design Specification

- **Date:** 2026-12-02
- **Status:** Approved
- **Scope:** Workspace migration from Go (`v1.2.0`) to Rust (`v2.0.0-m1`) and full delivery of **Milestone 1: Core Scanner, DSM Bloat Radar & Exact/Btrfs Remediation Engine**

---

## 1. Intent & Why

SynDirStat `v1.2.0` shipped as a Go + React package with treemaps, snapshot history, schedules, alerts, and basic SHA-256 file duplicate detection. To meet the long-term Synology DSM 7.2 / 7.3+ maintainer requirements—strict `< 150 MB` daemon RSS on 2 GB–4 GB NAS models, rotational HDD anti-thrash `FIEMAP` scheduling, five-tier deduplication, Btrfs `FIDEDUPERange` reflinking, and an upcoming SSH TUI—SynDirStat is moving to a statically linked Rust (`musl`) + Web UI architecture.

Milestone 1 establishes the permanent Rust Cargo workspace, preserves every existing capability users already rely on (cushion treemaps, snapshot diffs, recurring schedules, webhook alerts, access password lock, CSV/JSON export, DSM 7 SPK + `cpan.zip` repo publishing), adds Docker Compose (`Container Manager`) deployment, and delivers Tier 1 (Exact Files + Whole-Folder Rollup), Tier 5 (Synology Bloat Radar), rotational LBA scheduling, DSM Load Governor, `xattr` caching, and the Btrfs-aware Remediation Engine.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals (Milestone 1)
1. **Rust Cargo Workspace (`musl` static binaries):**
   - Replace `backend/` with `crates/syndirstat-core`, `crates/syndirstatd`, and `crates/syndirstat-tui` (Milestone 1 includes a CLI dry-run/scan entrypoint in `syndirstat-tui`; full interactive `Ratatui` TUI lands in Milestone 2).
   - Move `frontend/` to `web/` and embed compiled static assets into `syndirstatd` (`rust-embed` / build-time asset bundle).
   - Cross-compile clean static binaries (`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`) with zero `clippy` warnings and `< 150 MB` baseline RSS.
2. **Rotational HDD Anti-Thrash Scheduler & DSM Load Governor:**
   - Detect rotational backing disks across Synology MDADM (`md*`) and LVM (`dm-*`) layers via `/proc/mounts` and `/sys/dev/block/<maj>:<min>/slaves/*/queue/rotational`.
   - On rotational pools (`rotational == 1`), query first extent physical offset via `FS_IOC_FIEMAP`, sort file read batches by `(pool_id, physical_lba, inode)`, and enforce **1 sequential reader thread per rotational pool**. Enable parallel `rayon` readers (`4..8` threads) only on `rotational == 0` pools (and macOS dev hosts).
   - Lower worker CPU/IO priority (`nice` + Linux `ioprio_set` Idle/Best-Effort) and throttle batch reads dynamically when `/proc/stat` `iowait` or active `smbd` / Synology Photos I/O rises.
3. **Local-Only SQLite WAL Index, `inotify` Watcher & `xattr` Cache:**
   - Persist snapshots, schedules, settings, fingerprint caches, and remediation audit logs in SQLite `WAL` at `/data/index/syndirstat.db` (Docker) or `/var/packages/syn-dirstat/var/syndirstat.db` (SPK). Reject network mount paths (`NFS`, `SMB`/`CIFS`) via `statfs` check on startup.
   - Support opt-in `user.syndirstat.blake3` extended attributes (`v1:<size>:<mtime_sec>:<mtime_nsec>:<blake3_hex>`) so file moves/renames skip re-hashing.
   - Run an incremental `notify` (`inotify` on Linux) filesystem watcher on active watched roots (gracefully degrading if kernel `max_user_watches` is exhausted) to invalidate changed paths in the hash cache and mark live state dirty.
4. **Tier 5 — Synology Bloat Radar:**
   - Attribute both logical bytes and physical allocated bytes across `@synologydrive`, `#recycle`, `@eaDir` / `@syno_ea`, `@docker` (`overlay2` & volumes), `#snapshot` / `@sharesnap` (when `scan_dsm_internals = true`, isolated from active user-file totals so snapshots are not double-counted as user files), and stale files (`atime`/`mtime` older than `stale_access_days`, default `365`).
5. **Tier 1 — Exact Files & Whole-Folder Rollup:**
   - Expose exact contract parameters: `min_size` (`65536`), `hash_algo` (`xxh3` | `blake3` default | `sha256`), `ignore_eadir` (`true`), `detect_shared_extents` (`true`), `xattr_cache` (`false`).
   - Pipeline: Size bucketing -> `(dev, ino)` hardlink pruning + `FS_IOC_FIEMAP` shared-extent check -> LBA-sorted `4 KB` prefix + `4 KB` suffix `xxHash3` -> full `BLAKE3` (or `xxh3` / `SHA-256`) -> bottom-up **Whole-Folder Rollup** collapsing identical directory subtrees into single folder duplicate groups and suppressing their child files from loose-file groups.
6. **Synology Remediation & Data Safety Engine ("True Space Freed"):**
   - Compute both **Apparent Logical Space** and **Immediate Physical Disk Freed** via `FS_IOC_FIEMAP` (`FIEMAP_EXTENT_SHARED`), flagging extents pinned by Btrfs snapshots, `@synologydrive`, or existing reflinks.
   - Implement four actions:
     1. `reflink` (`FIDEDUPERange` ioctl — keeps both files, merges physical Btrfs extents).
     2. `recycle` (default — moves target into parent Shared Folder's `#recycle/<relative_path>`, preserving directory structure without overwriting).
     3. `hardlink` (atomic temp `link` + `rename` on same `st_dev`).
     4. `delete` (permanent `unlink` — requires explicit `confirm_permanent = true` double opt-in).
   - Enforce `dry_run = true` default, append-only SQLite `remediation_journal` audit log, deterministic **Keep-Rule DSL** (preferred roots -> readable/intact status + size -> `oldest`/`newest` mtime -> path cleanliness), and the hard invariant: **at least one valid, readable copy in every duplicate group must remain unselected**.
7. **Web UI (`web/`) & Packaging (`packaging/`):**
   - Add **File class** treemap coloring (`Video`, `Image`, `Archive`, `Audio`, `DSM System`, `Other`) and subtree click-to-filter duplicates.
   - Add **DSM Bloat Radar** panel/tab and upgrade **Duplicates** with Tier 1 parameters, live SSE progress + Stop, Whole-Folder Rollup cards, Shared-Extent badges, Keep-Rule visual builder, and the **Remediation Drawer** (Apparent vs. Physical Freed counters, Dry-Run preview, Execute, and Journal history).
   - Ship both `packaging/docker-compose.yml` (`Container Manager` target) and DSM 7 `SPK` build scripts (`scripts/build.sh`, `scripts/package.sh`, `scripts/update-repo.sh`, `publish-to-github.sh`).

### Non-Goals (Deferred to Milestones 2 & 3)
- **Milestone 2:** Tier 4 Zero-Extraction Archive X-Ray (`.zip`/`.7z`/`.rar` CRC32 headers & `.tar.*` SQLite offset sidecars) and full interactive `Ratatui` `syndirstat-tui` interface.
- **Milestone 3:** Tier 2 Perceptual Image Similarity (`pHash`/`dHash`/`wHash`/`Haar`/`CNN`, JPEG corruption guard, Image Diff Loupe) and Tier 3 Perceptual Video & Partial Sub-Clip Detection (`VAAPI`/`QSV` FFmpeg 3D-DCT, Chromaprint `clip_offset`, Dual Video Reviewer).

### Anti-Goals
- Never issue concurrent random file reads on rotational HDD pools (`rotational == 1`).
- Never default remediation to permanent `unlink()`.
- Never allow a batch remediation request to delete or quarantine every copy in a duplicate group.
- Never place SQLite `WAL`/`SHM` files on SMB/NFS network shares.
- Never link `GPL` / `LGPL` / `AGPL` crates (maintain clean-room MIT license compatibility verified by `cargo deny check licenses`).

---

## 3. Approaches Considered

1. **Full Rust Cargo Workspace Rewrite — Milestone 1 First (Selected)**
   - *Design*: Replace `backend/` with `crates/{syndirstat-core,syndirstatd,syndirstat-tui}`, relocate `frontend/` -> `web/`, cross-compile static `musl` binaries via `cargo zigbuild`, keep HTTP/JSON contracts compatible with existing views while adding Tier 1, Tier 5, `FIEMAP`, and Remediation endpoints.
   - *Trade-offs*: Requires porting existing Go endpoints (`volumes`, `scan`, `history`, `schedules`, `settings`, `auth`, `alerts`, `export`) to Axum/SQLite upfront, in exchange for predictable `< 150 MB` RSS without GC spikes, clean `ioctl` safety wrappers, shared core library for the Milestone 2 `Ratatui` TUI, and exact alignment with the maintainer architecture.
2. **Go Backend + Rust Sidecar Binary for Dedupe/Ioctls (Rejected)**
   - *Trade-offs*: Splits SQLite `WAL` ownership across two processes/runtimes, doubles SPK binary size, and complicates memory budgeting and TUI integration.
3. **Pure Go Implementation of All Spec Features (Rejected by User)**
   - *Trade-offs*: Faster short-term delta from `v1.2.0`, but diverges from the Rust maintainer architecture, `Ratatui` TUI crate plan, and low-RSS no-GC budget on 2 GB NAS devices.

---

## 4. Architecture & Module Design

### 4.1 Workspace & Directory Structure
```text
SynDirStat/
├── Cargo.toml                  # Workspace root + shared dependency versions
├── deny.toml                   # cargo-deny permissive license policy (MIT/Apache-2.0/BSD/MPL-2.0/BSL-1.0/CC0)
├── crates/
│   ├── syndirstat-core/        # Pure library: models, io_sched, fiemap, bloat, dedupe, remediate, db
│   ├── syndirstatd/            # Axum HTTP + SSE daemon, embedded web/dist, governor, watcher, auth
│   └── syndirstat-tui/         # CLI binary (--dry-run scan/dedupe/remediate in M1; Ratatui UI in M2)
├── web/                        # React + TypeScript + Vite + D3 UI (moved from frontend/)
├── packaging/
│   ├── Dockerfile              # Multi-stage static musl container image
│   ├── docker-compose.yml      # Synology Container Manager compose (/volume1, /data/index, optional /dev/dri)
│   ├── INFO.template           # DSM 7 SPK metadata
│   ├── conf/privilege          # DSM 7 SPK privilege config
│   ├── scripts/                # DSM 7 start-stop-status, pre/post inst/upgrade/uninst
│   └── ui/                     # DSM 7 app launcher config & icons
└── scripts/                    # build.sh (web + cargo zigbuild musl), package.sh, build_spk.py, update-repo.sh
```

### 4.2 Compact In-Memory Tree (`< 150 MB` RSS Budget)
To keep daemon RSS under `150 MB` even on 2-million-file volumes:
- `syndirstat-core::tree` stores scan trees in a flat arena `Vec<ArenaNode>` indexed by `u32` node IDs instead of heap-allocated boxed pointers per file:
  - Name bytes live in a contiguous `StringArena` (`u32` offset + `u16` len).
  - Children of a directory occupy a contiguous slice `(first_child: u32, child_count: u32)` sorted descending by logical size after bottom-up aggregation.
  - Per-node footprint is `~48 bytes` (`2M` files ≈ `96 MB` peak arena, zero per-node `String`/`Vec` heap headers!), serialized straight to/from streaming `gzip` JSON for SQLite snapshots and HTTP responses so existing `web/` hydration works unchanged.

### 4.3 Platform Abstraction (`linux` vs `macos` / `other`)
`syndirstat-core::platform` isolates OS-specific syscalls behind safe traits with compile-time `#[cfg(target_os = "linux")]` implementations and portable POSIX fallbacks on macOS so development and unit tests run natively on macOS and Linux CI:

| Capability | Linux (`musl`) Implementation | macOS / Fallback Implementation |
|---|---|---|
| Pool rotational detection | `/proc/mounts` + `/sys/dev/block/<maj>:<min>` recursive `slaves/` walk -> `queue/rotational` | Reports `rotational = false` (configurable override in tests) |
| Extent mapping (`FIEMAP`) | `ioctl(fd, FS_IOC_FIEMAP, ...)` returning first physical LBA + `shared_bytes` (`FIEMAP_EXTENT_SHARED`) + extent digest | `first_lba = 0`, `shared_bytes = 0` (mockable `ExtentProvider` trait for unit tests!) |
| Reflink dedupe | `ioctl(src_fd, FIDEDUPERange, ...)` in 16 MiB chunks | Returns `UnsupportedOnFilesystem` (mockable in unit tests via trait) |
| Local-DB guard | `statfs` `f_type` rejects `NFS`, `SMB`, `SMB2`, `CIFS` | `statfs` `f_fstypename` rejects `nfs`, `smbfs`, `webdav` |
| Load Governor | `setpriority` + `syscall(SYS_ioprio_set, ...)` + `/proc/stat` `iowait` & `/proc/*/comm` (`smbd`) | `setpriority` (`nice`) no-op throttle |
| Extended attributes | `xattr` crate (`user.syndirstat.blake3`) | `xattr` crate (`user.syndirstat.blake3`) |

### 4.4 Rotational Anti-Thrash Scheduler (`io_sched`)
1. Every candidate file carries `(dev: u64, ino: u64)`.
2. `PoolTopology::discover()` groups `dev` IDs into physical storage pools (`PoolId`) and records `is_rotational: bool`.
3. Before reading any file data (both `4 KB` partial micro-hashes and full content hashes):
   - **Rotational pool (`is_rotational == true`)**: A **single dedicated OS thread per pool** queries `fiemap_first_lba(path)` (falling back to `ino` if `FIEMAP` returns inline/unknown), sorts the batch ascending by `(first_lba, ino)`, and reads sequentially using a reusable `128 KiB` aligned buffer while consulting `LoadGovernor::pace()`.
   - **Non-rotational pool (`is_rotational == false`)**: Dispatches across a bounded `rayon::ThreadPool` (`4..8` threads) sorted by `ino`.

### 4.5 Tier 5: Synology Bloat Radar (`bloat`)
During volume traversal, directories matching DSM internal markers are classified into five categories (`BloatCategory`):
- `SynologyDrive`: `/volume*/@synologydrive`
- `RecycleBin`: `#recycle`
- `SynoMetadata`: `@eaDir`, `@syno_ea`
- `Docker`: `/volume*/@docker` (separating `overlay2`, `volumes`, `containers`, and `image`)
- `Snapshots`: `#snapshot`, `@sharesnap`

**Accounting rule (Builder Call):**
- When `scan_dsm_internals = true` (default) and `skip_snapshots = true`: `#snapshot` / `@sharesnap` directories are **not** added into active user tree `total_bytes` (preventing false 5× logical inflation on snapshot-heavy shares), while `@synologydrive`, `@docker`, `#recycle`, and `@eaDir` **are** scanned and attributed in `BloatReport` with both `logical_bytes` and `physical_allocated_bytes`. If `#snapshot` directories are readable (e.g., Docker mode with root read mount), Bloat Radar optionally tallies exclusive vs. shared snapshot bytes via `FIEMAP_EXTENT_SHARED` in a bounded pass without polluting the user file tree.
- Any regular file outside DSM system folders whose `max(atime, mtime)` is older than `stale_access_days` (default `365`) is tallied under `stale_bytes` / `stale_files_count`.

### 4.6 Tier 1: Exact Files & Whole-Folder Rollup (`dedupe::exact`)
Parameters (`ExactDedupeParams`):
- `scope_path: Option<String>` (optional subtree filter from Treemap click)
- `min_size: u64` (default `65536`)
- `hash_algo: HashAlgo` (`Xxh3` | `Blake3` [default] | `Sha256`)
- `ignore_eadir: bool` (default `true`)
- `include_recycle: bool` (default `false`)
- `detect_shared_extents: bool` (default `true`)
- `xattr_cache: bool` (default `false`)

**DSM System & `#recycle` Isolation Rules (Builder Call):**
- All `/volume*/@*` DSM system directories (`@docker`, `@synologydrive`, `@appstore`, `@appdata`, `@database`, `@ActiveBackup`, `@iSCSI`, `@sharesnap`, etc.) and `#snapshot` are **always excluded** from Tier 1 deduplication and **hard-blocked** at the server level from mutating remediation (`recycle`, `reflink`, `hardlink`, `delete`). Those directories belong strictly to Tier 5 Bloat Radar.
- `#recycle` directories are excluded from Tier 1 deduplication by default (`include_recycle = false`). When `include_recycle = true`, any path inside `#recycle` is ranked strictly *below* all live share paths in `KeepPolicy` so a deleted recycle-bin copy can never outrank a live file under `oldest` timestamp rules, and `action: "recycle"` skips targets already inside `#recycle`.

Four-stage pipeline with live SSE telemetry (`/api/duplicates/events` + `/api/duplicates/cancel`):
1. **Arena Tree Filter & Size Bucketing**: Collect regular files `>= min_size` within `scope_path` (excluding `/volume*/@*`, `#snapshot`, `@eaDir`/`@syno_ea` when `ignore_eadir = true`, and `#recycle` when `include_recycle = false`). Discard unique sizes.
2. **Hardlink & Shared-Extent Inspection**:
   - `lstat` candidates: collapse identical `(dev, ino)` hardlinks so hardlinked siblings are never counted as separate reclaimable copies.
   - When `detect_shared_extents = true`, query `FIEMAP` extent list `(physical_offset, length, flags)`: if two files on the same Btrfs pool map to identical physical extent ranges, mark them `already_reflinked = true` (`physical_reclaimable = 0`) so users see they already share physical disk blocks.
3. **Progressive Hashing (SQLite + `xattr` Cached)**:
   - Check SQLite `file_hashes(path, size, mtime_sec, mtime_nsec)` (and `user.syndirstat.blake3` when `xattr_cache = true`).
   - Uncached size-collision files run through the Rotational Anti-Thrash Scheduler:
     - **Stage 3a**: `4 KB` head + `4 KB` tail `xxHash3` (`u128` / 16-byte digest). Drop unique partial hashes immediately.
     - **Stage 3b**: Full stream hash (`BLAKE3` default, `xxHash3`, or `SHA-256`) on surviving collisions; persist to SQLite `file_hashes` in batched transactions (and write `xattr` if enabled and `algo == Blake3`).
4. **Whole-Folder Rollup (Two-Pass Sidecar-Safe Rollup — Builder Call)**:
   - Real NAS media/project folders often contain `< min_size` sidecars (`.srt`, `.nfo`, `.xmp`, `README`) alongside large files, plus DSM `@eaDir` thumbnail dirs on indexed shares.
   - **Pass 4a (Structural Pre-Match)**: For directories with `total_size >= min_size`, `>= 1` regular user file, and zero children skipped by user `exclude_patterns` or `EACCES`, compute a structural signature over `sorted[(entry_name, entry_kind, size)]` (ignoring `@eaDir` / `@syno_ea`).
   - **Pass 4b (Complete Content Verification)**: For structural collision buckets only, hash any remaining `< min_size` regular user files on demand via the Rotational Scheduler and compute `BLAKE3(sorted[(entry_name, entry_kind, content_signature, size)])`. Two folders roll up only when **100% of regular user files** inside them match byte-for-byte.
   - Prune sub-directories whose parent directory is already part of an equal-cardinality folder group (maximal subtree rollup), emit them as `kind: "folder"` duplicate groups, and omit covered child files from loose `kind: "file"` groups.

### 4.7 Deterministic Keep-Rule Engine & Remediation (`remediate`)
#### Keep-Rule Priority Tuple (`KeepPolicy`)
```json
{
  "preferred_roots": ["/volume1/photo", "/volume1/music"],
  "protected_roots": ["/volume1/Masters"],
  "time_pref": "oldest",
  "prefer_clean_paths": true
}
```
Within every duplicate group, items are ranked by:
1. **Protected Root Lock**: Any item under `protected_roots` cannot be selected for removal (`locked_keeper = true`). If *all* items in a group lie inside `protected_roots`, `0` items are auto-selected for removal.
2. **Live Share vs. `#recycle`**: Live paths always outrank paths inside `#recycle` so recycled copies are never elected keeper over live files.
3. **Readable & Intact**: Verified via `lstat` (exists, regular file/dir, unchanged `size` & `mtime` since scan).
4. **Preferred Root Rank**: Lowest index in `preferred_roots` wins over non-preferred paths.
5. **Timestamp Preference**: `oldest` (`min mtime`) or `newest` (`max mtime`).
6. **Path Cleanliness**: No copy-noise tokens (`/\(\d+\)|\bcopy\b|~/i`) -> shallowest path depth -> shortest filename -> lexicographic path tie-breaker.

Top-ranked item becomes `keeper`; remaining non-protected items become candidate targets.

#### Folder-Group & `#recycle` Execution Rules (Builder Call)
- **Folder Groups (`kind: "folder"`)**:
  - `reflink` and `hardlink` walk matching relative regular-file pairs `(keeper_dir/<rel>, target_dir/<rel>)` recursively (skipping `@eaDir`/`@syno_ea`), merging data extents or hardlinking files while leaving both directory trees intact.
  - `recycle` and `delete` move or remove the target directory tree (including any `@eaDir` thumbnails inside that target folder) only after re-verifying every regular user file in `keeper_dir` still exists on disk.
- **`#recycle` Path Resolution**:
  - For DSM Shared Folder paths (`/volumeN/<share>/<rel>`): targets `/volumeN/<share>/#recycle/<rel>`. If `/volumeN/<share>/#recycle` does not exist (DSM Recycle Bin disabled on that share), `remediate/plan` flags it and `remediate/execute` rejects `action: "recycle"` unless `create_recycle_if_missing: true` is explicitly set (in which case `#recycle` is created `0700`), prompting the user to enable Recycle Bin in DSM Control Panel or opt in.
  - For non-`/volume*` mounts (single-share Docker bind mounts such as `/media/<rel>` or local dev/test roots): anchors at `<scan_root>/#recycle/<rel>` and creates `#recycle` (`0700`) automatically. Collision names append `.<unix_ts>` and never overwrite existing recycled files.

#### Remediation Execution & True Space Freed
- `POST /api/remediate/plan` (always `dry_run = true`):
  - Re-validates every group's keeper on disk and enforces `unselected_valid_count >= 1` per group.
  - Queries `FIEMAP` on each target path (recursively for folder groups):
    - `apparent_bytes`: logical `size` of selected targets.
    - `physical_freed_bytes`: physical non-shared extent bytes (for `recycle`, `hardlink`, `delete`) OR physical non-shared duplicate extent bytes eligible to merge with keeper (for `reflink` on same Btrfs mount).
    - `pinned_bytes`: bytes carrying `FIEMAP_EXTENT_SHARED` (for delete/recycle, warns that snapshots or Synology Drive versions retain those blocks until snapshots expire).
- `POST /api/remediate/execute`:
  - Accepts `{ action: "recycle" | "reflink" | "hardlink" | "delete", dry_run: bool, confirm_permanent: bool, create_recycle_if_missing?: bool, operations: [{ group_id, keeper_path, target_paths }] }`.
  - Defaults `dry_run` to `true` if omitted!
  - Hard-rejects any target or keeper under `/volume*/@*` or `#snapshot`.
  - Re-checks `keeper_path` exists and matches expected size/hash right before mutating each `target_path`.
  - Logs every item outcome to SQLite `remediation_journal` and returns summary + per-item results.

### 4.8 HTTP API Surface (`syndirstatd`)
Preserves all `v1.2.0` routes so existing views work seamlessly, and adds Milestone 1 endpoints:
- Existing preserved routes:
  - `GET /api/volumes`, `POST /api/scan`, `POST /api/scan/cancel`, `GET /api/scan/status`, `GET /api/scan/events`, `GET /api/scan/latest`
  - `GET /api/history`, `GET|DELETE /api/history/:id`, `POST /api/history/compare`, `POST /api/history/prune`
  - `GET|POST /api/schedules`, `DELETE /api/schedules/:id`, `POST /api/schedules/:id/run`
  - `GET|POST /api/settings`, `POST /api/alerts/test`, `GET /api/export`, `GET /api/health`
  - `GET /api/auth/status`, `POST /api/auth/login`, `POST /api/auth/logout`, `POST /api/auth/password`
- New / upgraded Milestone 1 routes:
  - `GET /api/bloat?snapshot_id=...` — Full Tier 5 DSM Bloat Radar breakdown + stale-file summary + pool rotational topology.
  - `POST /api/duplicates` — Starts (or returns cached) Tier 1 Exact + Whole-Folder Rollup scan with `{ snapshot_id?, scope_path?, min_size?, hash_algo?, ignore_eadir?, detect_shared_extents?, xattr_cache? }`.
  - `GET /api/duplicates/events` & `POST /api/duplicates/cancel` — Live SSE progress (`stage`, `files_done`, `files_total`, `bytes_hashed`, `pool_mode: "rotational_lba" | "parallel_ssd"`) and cancellation.
  - `POST /api/duplicates/rank` — Applies a `KeepPolicy` to the current `DuplicateReport` instantaneously without re-hashing.
  - `POST /api/remediate/plan` — Computes `dry_run` True Space Freed (`apparent_bytes`, `physical_freed_bytes`, `pinned_bytes`) and validates invariants.
  - `POST /api/remediate/execute` — Runs `#recycle`, `FIDEDUPERange` reflink, `hardlink`, or `delete` (with `confirm_permanent` gate) and writes to `remediation_journal`.
  - `GET /api/remediate/journal` — Lists recent remediation audit log entries.

---

## 5. Deployment & Packaging

1. **Docker Compose (`packaging/docker-compose.yml` + `packaging/Dockerfile`)**:
   - Primary full-capability deployment for DSM 7.2/7.3 `Container Manager`: mounts `/volume1:/volume1` (read-write for `#recycle`/`FIDEDUPERange` or `:ro` for analysis-only), `/data/index` on a local volume path, optional `/dev/dri:/dev/dri` (ready for Milestone 3 VAAPI), and exposes port `8742`.
2. **DSM 7 Native SPK (`packaging/INFO.template`, `scripts/package.sh`)**:
   - Bundles static `musl` `syndirstat-amd64` and `syndirstat-arm64` binaries into `syn-dirstat-{x86_64,arm64,all}-2.0.0.spk` (`run-as: package`, SQLite index in `/var/packages/syn-dirstat/var`). When running unprivileged without write access on a share, `remediate/execute` surfaces a clear DSM Shared Folder permission message while read-only scanning, `FIEMAP` (readable files), and dry-run planning continue to work.
3. **CLI (`syndirstat-tui` in Milestone 1)**:
   - Supports `syndirstat-tui scan <path>` and `syndirstat-tui dedupe <path> [--dry-run]` (defaulting strictly to `--dry-run = true`) so SSH users can test the core engine immediately ahead of Milestone 2's interactive `Ratatui` interface.

---

## 6. Verification & Pre-Merge Gates

1. **Toolchain Setup**: Install `rustup` (stable Rust + `x86_64-unknown-linux-musl` + `aarch64-unknown-linux-musl` + `clippy`) and `zig` + `cargo-zigbuild` + `cargo-deny` on macOS and in `.github/workflows/syndirstat-build.yml`.
2. **Automated Tests (`cargo test --workspace`)**:
   - Unit + integration tests with mockable `ExtentProvider` / `ReflinkProvider` covering:
     - Hardlinks (`(dev, ino)` never flagged as reclaimable duplicates).
     - Symlinks (never followed out of root).
     - Zero-byte files (ignored in dedupe).
     - Corrupt/unreadable files mid-scan (never chosen as keeper; never crash worker).
     - Rotational pool (`rotational == 1`) single-threaded LBA sort order assertion vs SSD parallel path.
     - Whole-folder rollup collapsing identical directory trees and suppressing child loose files.
     - Keep-Rule DSL determinism and hard rejection of any batch that would remove all valid copies in a group.
     - `#recycle` relative-path preservation + collision rename, `FIDEDUPERange` mock execution, `dry_run = true` zero-filesystem-mutation guarantee, and SQLite `remediation_journal` audit entries.
3. **Static Analysis & Cross-Compile**:
   - `cargo clippy --workspace --all-targets -- -D warnings` passes with 0 warnings.
   - `cargo deny check licenses` passes with 0 copyleft violations.
   - Both `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` binaries build cleanly and report RSS well below `150 MB`.
4. **End-to-End Browser Verification**:
   - Verify all views (`Overview` Disk Utility bar + Bloat Radar, `Treemap` file-class colors + subtree dedupe handoff, `Directories`, `Files`, `Duplicates` + Keep-Rule builder + Remediation Drawer dry-run & `#recycle` move, `File types`, `History`, `Settings` + Access lock) in the live browser with zero console errors.

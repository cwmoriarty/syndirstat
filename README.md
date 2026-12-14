# SynDirStat

Self-hosted Rust + Web UI disk space visualizer and Btrfs-aware duplicate finder for **Synology DSM 7.0+**.

SynDirStat runs directly on the NAS with a `< 150 MB` memory footprint, mapping volumes into interactive squarified cushion treemaps, attributing hidden DSM bloat, and finding exact file and whole-folder duplicates without thrashing spinning RAID arrays.

---

## Features

- **Squarified and Cushion Treemaps**:
  - Visibility-pruned D3 squarified layout with 2-layer Canvas rendering and O(1) spatial grid hit-testing.
  - Color by file extension, **file class** (`Video`, `Image`, `Archive`, `Audio`, `DSM System`, `Other`), folder branch, or depth.
  - Step-in zoom, breadcrumbs, keyboard shortcuts (`1`–`8` tabs, `/` filter, `Backspace` parent), and one-click **Find duplicates here** subtree handoff.
- **DSM Bloat Radar**:
  - Tracks logical and physical allocated bytes across `@synologydrive`, `#recycle`, `@eaDir`, `@docker`, `#snapshot`, and stale files (`> 365 days`).
  - Isolates `#snapshot` / `@sharesnap` trees from active user totals so Btrfs snapshots do not inflate volume counts.
- **Multi-Tier Deduplication (`Exact`, `Image`, `Video`, `Archive`)**:
  - **Exact & Whole-Folder Rollup**: Inspects Linux `/sys/dev/block` slave queues, enforces **1 sequential LBA-sorted (`FS_IOC_FIEMAP`) reader thread per rotational HDD pool** and parallel `rayon` readers on SSD/NVMe pools, paced by a DSM Load Governor (`nice` / `ioprio` + `iowait` throttling). Progressive pipeline uses size bucketing, hardlink/`FIEMAP` shared-extent collapse, `4 KB` head+tail `xxHash3`, and streaming `BLAKE3` / `xxHash3` / `SHA-256` with SQLite WAL + `user.syndirstat.blake3` `xattr` caching.
  - **Perceptual Image Deduplication & Diff Loupe**: Multi-hash visual matching (`pHash`, `dHash`, `wHash`, Haar wavelet, and bundled `MobileNetV3-Small` 1024-D penultimate ONNX embeddings via pure-Rust `tract-onnx`, with automatic 128-D spatial color/HOG fallback) with EXIF/orientation awareness, defect checks, and a Web UI Image Diff Loupe for side-by-side pixel comparison.
  - **Perceptual Video Deduplication, Storyboards & Dual Video Reviewer**: Keyframe 3D-DCT and audio chroma sub-clip matching powered by a bundled static LGPLv2.1 `ffmpeg` binary for out-of-the-box software decode (with optional `/dev/dri` VA-API/QSV hardware acceleration when a hardware-capable system/DSM or Docker `ffmpeg` is present), on-demand SQLite-cached 5-frame storyboard filmstrips, and a synchronized Dual Video Reviewer in the Web UI.
  - **Archive X-Ray**: Inspects `.zip`, `.7z`, and `.rar` central headers read-only in fast Header CRC X-Ray mode (with bounded `lzma-rust2` LZMA/LZMA2 header decoding), plus `.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`, `.tar.xz`/`.txz` (streamed via `lzma-rust2`), `.tar.zst`/`.tzst`, and nested archives in Deep Stream mode to flag redundant archives and archive-vs-unpacked file matches.
- **Interactive SSH TUI (`syndirstat-tui`)**:
  - Run `syndirstat-tui tui` over SSH for a keyboard-driven Ratatui treemap, directory browser, bloat view, and multi-tier duplicate manager (`syndirstat-tui scan` and `syndirstat-tui dedupe` remain available for scripted dry runs).
- **Btrfs-Aware Remediation & Keep-Rule Engine**:
  - Computes both **Apparent Logical Space** and **Immediate Physical Disk Freed** (`FIEMAP_EXTENT_SHARED`).
  - Four actions (`dry_run = true` by default): **Move to `#recycle`** (quarantine default), **Reflink Btrfs extents** (`FIDEDUPERange` CoW merge keeping both files), **Replace with hardlink**, and **Permanent delete** (double opt-in).
  - Deterministic Keep-Rule ranking (`Oldest`/`Newest`, preferred roots, protected roots, clean path priority), append-only SQLite `remediation_journal` audit log, and hard safety invariant keeping `>= 1` readable copy in every group.
- **Snapshots, Streaming Exports, Schedules, Watcher & LAN Security**:
  - Contiguous `56`-byte `ArenaNode` tree persisted as streaming gzip JSON in local SQLite WAL (`statfs` rejects SMB/NFS/WebDAV mounts), with 64 KiB chunked streaming for `/api/snapshot`, `/api/history/{id}`, and `/api/export` (JSON/CSV).
  - Lockstep snapshot diffing, recurring scheduler (`hourly`, `daily`, `weekly`) with optional report-only post-scan dedupe digests and reclaimable-GB webhook alerts, configurable DSM scanner settings (`scan_dsm_internals`, `stale_access_days`), incremental `notify` cache invalidation, `O_NOFOLLOW`/`fstat` file-descriptor guards, same-origin CSRF protection, and optional PBKDF2-SHA256 access lock.

---

## Installation on Synology DSM 7

### Option 1: Docker Compose (Synology Container Manager)
```bash
cd packaging
docker compose up -d
```
Open `http://<nas-ip>:8742`.

### Option 2: Community Package Source (`cpan.zip`)
1. Open **Package Center** -> **Settings** -> **Package Sources** -> **Add**.
2. Enter **Name**: `cpan.zip` and **Location**: `https://cpan.zip`.
3. Switch to the **Community** tab and install **SynDirStat** (or manually upload `syn-dirstat-all-3.1.0.spk` from [https://cpan.zip](https://cpan.zip)).

---

## Workspace Layout & Build

- `crates/syndirstat-core`: Platform `FIEMAP`/`FIDEDUPERange` layer, `ArenaNode` scanner, Bloat Radar, SQLite WAL store, LBA I/O scheduler, progressive deduplicator, and remediation engine.
- `crates/syndirstatd`: Axum HTTP + SSE daemon with embedded `web/dist`, PBKDF2/cookie auth, scheduler, webhook alerts, and `notify` watcher.
- `crates/syndirstat-tui`: Interactive Ratatui SSH TUI (`syndirstat-tui tui`) and CLI (`syndirstat-tui scan` / `syndirstat-tui dedupe`).
- `web/`: React 18 + TypeScript + Vite + D3 UI.
- `packaging/`: `Dockerfile`, `docker-compose.yml`, and DSM 7 SPK templates/scripts.

### Prerequisites
- Rust stable (`1.85+`, `edition = "2024"`) with `x86_64-unknown-linux-musl` & `aarch64-unknown-linux-musl` targets
- `zig` + `cargo-zigbuild` + `cargo-deny`
- Node.js 20+ and Python 3

### Test & Package
```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check licenses

./scripts/build.sh
./scripts/package.sh
./scripts/update-repo.sh
```

---

## License

MIT License.

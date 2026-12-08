# SynDirStat Architecture

## 1. Overview

SynDirStat is a self-hosted storage visualizer and Btrfs-aware duplicate detector for Synology DSM 7.0+. It compiles to a statically linked `musl` Rust daemon (`syndirstatd`) embedding the React + TypeScript + D3 Web UI (`web/dist`) and backed by a local SQLite WAL index.

```
+-------------------------------------------------------------------------------+
|                     Synology DSM 7 / Browser / Container                      |
|           (Package Center App or Container Manager -> :8742)                  |
+-------------------------------------------------------------------------------+
                                       |
                                       v
+-------------------------------------------------------------------------------+
|                        syndirstatd (Axum + Tokio, musl)                       |
|                                                                               |
|  [REST, SSE, CSRF & PBKDF2 Auth]   [Scheduler & Alerts]   [notify Watcher]    |
|                 |                           |                     |           |
|                 +---------------------------+---------------------+           |
|                                             v                                 |
|                              syndirstat-core Library                          |
|   +--------------------+  +----------------------+  +----------------------+  |
|   | 56B Arena Scanner  |  | Rotational LBA Sched |  | Btrfs Remediation    |  |
|   | & DSM Bloat Radar  |  | & Multi-Tier Dedupe  |  | (FIDEDUPERange /     |  |
|   |                    |  | (Exact/Img/Vid/Arch) |  |  #recycle / Journal) |  |
|   +--------------------+  +----------------------+  +----------------------+  |
|                 |                           |                     |           |
|                 v                           v                     v           |
|       [Local SQLite WAL DB]       [POSIX / Btrfs /proc/mounts / FIEMAP]       |
+-------------------------------------------------------------------------------+
```

---

## 2. Core Systems Invariants

1. **Compact Contiguous Arena (`crates/syndirstat-core/src/tree.rs`)**:
   - Directory trees use a flat `Vec<ArenaNode>` (`56` bytes per node, `u32` indices) and contiguous `names: Vec<u8>` raw byte storage.
   - Keeps baseline daemon RSS well below `150 MB` while preserving non-UTF8 POSIX paths on disk and streaming lossy UTF-8 JSON + gzip blobs without recursive stack growth.
2. **Rotational HDD Anti-Thrash Scheduler (`io_sched.rs`, `governor.rs`, `platform.rs`)**:
   - Inspects `/proc/mounts` and `/sys/dev/block/<maj>:<min>/slaves/*/queue/rotational` (including partition parent disk fallback).
   - Pools backed by spinning disks (`is_rotational == true`) run strictly **1 sequential reader thread per pool** sorted by `(first_lba, ino)` via `FS_IOC_FIEMAP`, paced by `LoadGovernor` (`nice`, `ioprio_set`, and `/proc/stat` `iowait`). Non-rotational SSD/NVMe pools use a bounded `rayon` pool.
3. **Local-Only SQLite WAL Store (`db.rs`, `diff.rs`)**:
   - Startup checks `statfs` and rejects network mounts (`NFS`, `SMB`/`SMB2`, `CIFS`, `webdav`).
   - Compresses/decompresses `tree_gzip` outside the SQLite connection mutex, runs iterative lockstep snapshot diffs (`Top 500` + exact counts), and invalidates `file_hashes` path prefixes via B-tree byte-range bounds.
4. **Multi-Tier Deduplication & Sidecar-Safe Folder Rollup (`dedupe.rs`, `image_dedupe.rs`, `video_dedupe.rs`, `archive.rs`)**:
   - Excludes `/volume*/@*` and `#snapshot` trees from deduplication.
   - Verifies `fstat(fd)` size and nanosecond `mtime` pre- and post-read so concurrent file mutations are never cached or mis-grouped.
   - **Exact & Folder Rollup**: Two-pass folder rollup pre-matches directory structure (ignoring `@eaDir`), hashes `< min_size` sidecars on demand, and collapses directories only when 100% of regular user files match byte-for-byte.
   - **Image, Video & Archive Tiers**: Supports perceptual image matching (`pHash`, `dHash`, `wHash`, Haar wavelet, CNN descriptors), keyframe 3D-DCT + audio chroma video sub-clip matching via bundled static LGPLv2.1 `ffmpeg` (optional `/dev/dri` VA-API/QSV with hardware-capable system/Docker `ffmpeg`), and read-only Archive X-Ray (`.zip`/`.7z`/`.rar` Header CRC X-Ray and `.tar*`/nested Deep Stream).
5. **True Space Freed & Safe Remediation (`remediate.rs`)**:
   - Queries `FIEMAP_EXTENT_SHARED` to separate apparent logical savings from physical reclaimable blocks.
   - Defaults `dry_run` to `true`, defaults live cleanup to `#recycle` quarantine with collision-free suffixes, supports Btrfs `FIDEDUPERange` (`16 MiB` windows) extent merging, requires explicit confirmation for permanent delete, logs every item to `remediation_journal`, and enforces `>= 1` intact unselected keeper per group.

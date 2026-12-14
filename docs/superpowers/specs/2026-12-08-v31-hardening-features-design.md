# SynDirStat v3.1.0 Design Specification — Audit Hardening, CI Acceleration, Scheduled Digests, Video Storyboards & Bundled ONNX Photo Embeddings

- **Date**: 2026-12-08
- **Status**: Draft (Pending Approval)
- **Target Release**: `v3.1.0` (`3.1.0-0001` DSM SPK)
- **Repositories**: `cwmoriarty/syndirstat` (primary) and `cwmoriarty/cwmoriarty` (Synology community package repository; `cwmoriarty/README.md` must never be modified)

---

## 1. Intent & Why

SynDirStat `v3.0.0` shipped 4-tier deduplication (Exact, Perceptual Images, Perceptual Videos, and Archive X-Ray), interactive media review modals, the `Ratatui` SSH TUI, and bundled static LGPLv2.1 `ffmpeg`. Following the `v3.0.0` 4-angle audit and release, two sets of improvements remain to make SynDirStat faster to build, safer under adversarial inputs or huge file trees, and more useful for hands-off Synology NAS maintenance:

1. **Audit Hardening, Memory Streaming & CI Speed**: Eliminate the remaining unbounded buffers (`lzma-rs` `LzAccumBuffer`, `/api/snapshot` and `/api/export` full-response `Vec<u8>` materialization), close TOCTOU file-descriptor race windows (`O_NOFOLLOW` + post-open `fstat` and post-copy directory sync/verification), expose `scan_dsm_internals` and `stale_access_days` in `SettingsView`, and cut GitHub Actions CI runtime from ~71 minutes to ~6–10 minutes.
2. **Three `v3.1.0` Features**:
   - **Scheduled Dedupe Digests**: Let scheduled overnight scans optionally run an automatic duplicate pass (`exact`, `image`, `video`, or `archive`), record reclaimable space on the schedule, and send a webhook alert when reclaimable space exceeds a user-set GB threshold.
   - **Video Storyboard Filmstrips**: Render 5-frame visual contact sheets via bundled `ffmpeg` on demand (cached in SQLite) so users can spot trims, intros, or watermarks directly in `DuplicatesView` and click any frame to jump to that timestamp in `DualVideoReviewer`.
   - **Bundled ONNX `MobileNetV3` Semantic Photo Embeddings**: Ship a compact quantized `mobilenetv3-small.onnx` (~3–4 MB, permissive BSD-3-Clause torchvision weights) inside the SPK and Docker image and evaluate it via pure-Rust `tract-onnx` so `Images -> CNN` works offline on air-gapped Synology units out of the box.

---

## 2. Goals, Non-Goals & Anti-Goals

### Goals
- Keep idle daemon RSS `< 25 MB` and active scan/dedupe RSS `< 150 MB` even on 1M-file trees and malicious `.xz`/`.7z` streams.
- Keep rotational HDD pools strictly single-reader and LBA-ordered across all background and scheduled tasks.
- Bundle `mobilenetv3-small.onnx` as a separate package file loaded lazily on first `CNN` run (`OnceLock`), with automatic fallback to the 128-D spatial color + HOG descriptor if the file is absent in custom dev setups.
- Keep `syn-dirstat-all-3.1.0.spk` `< 40 MB` (well below GitHub's 100 MB file limit) and 100% compliant with `cargo deny check licenses`.
- Reduce GitHub Actions CI + multi-arch GHCR publish time by >80% by eliminating QEMU `arm64` Rust compilation and source-compiled Cargo tools.

### Non-Goals
- Automatic unattended deletion or `#recycle` execution during scheduled scans (scheduled dedupe passes are **report-and-alert only**; destructive or reflink actions always require explicit user confirmation).
- GPU/NPU ONNX execution providers (`ort` / C++ `libonnxruntime.so`); `tract-onnx` CPU inference on `224×224` thumbnails is pure-Rust, static-`musl` compatible, and fast enough for NAS photo libraries.
- Storing storyboard `.jpg` sidecar files inside user NAS shared folders (all caches live inside SynDirStat's local SQLite database).

### Anti-Goals (Failure Modes Even If Technically Functional)
- Loading `tract-onnx` or `mobilenetv3-small.onnx` into memory at daemon startup when `CNN` mode is never invoked.
- Spawning extra `ffmpeg` storyboard processes for every video during `find_video_duplicates` on rotational HDD pools.
- Modifying `/Users/cwm/Documents/dev/cwmoriarty/README.md` during repository publication.

---

## 3. Constraints

- **License Hygiene (`deny.toml`)**: Strictly permissive Rust crates (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `MPL-2.0`, `BSL-1.0`, `CC0-1.0`, `Zlib`, `Unicode-3.0`) and permissive model weights (`BSD-3-Clause` torchvision `MobileNetV3-Small` + `THIRD_PARTY_LICENSES.txt` attribution).
- **Static Linux `musl` Targets**: All crates must compile cleanly for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` via `cargo-zigbuild` with `-D warnings`.
- **Backward Compatibility**: Existing `v1.2`, `v2.0`, and `v3.0` SQLite databases (`snapshots`, `schedules`, `settings`, `media_signatures`, `archive_entries`) must migrate in place without data loss. Existing API clients omitting new schedule or storyboard parameters must continue to work unchanged.
- **UI & Copy Standards**: `milkweed.app` green palette (`#2d6a4f` light / `#74c69d` dark), WCAG AA contrast, native `<dialog>` modals, and short, plain UI copy free of buzzwords.

---

## 4. Approaches Considered

### Approach 1 (Selected): Package-File ONNX + Lazy SQLite-Cached Storyboards + Unified Scheduler Pass
- Ship `mobilenetv3-small.onnx` (~3–4 MB) as an external file in `package/models/mobilenetv3.onnx` (SPK), `/usr/local/share/syndirstat/models/mobilenetv3.onnx` (Docker), and `build/models/mobilenetv3.onnx` (local dev), loaded lazily via `OnceLock` on first `CNN` dedupe request.
- Render 5-frame (`800×90` JPEG) video storyboards lazily via `GET /api/media/video/storyboard?path=...` behind the 2-permit media decode semaphore, caching blobs in SQLite `video_storyboards` keyed by `(path, mtime_ns, size)` and invalidated by `invalidate_path_prefix`.
- Run optional post-scan scheduled dedupe inside `execute_scan_task`, stream `/api/snapshot` & `/api/export` through a bounded 64 KiB `ChannelWriter`, replace `lzma-rs` with `lzma-rust2`, add `O_NOFOLLOW` + `fstat` guards, and reuse `cargo-zigbuild` `musl` binaries directly in multi-arch Docker CI.
- **Why chosen**: Keeps daemon startup memory untouched (~11 MB idle RSS), avoids duplicate `include_bytes!` bloat across 4 cross-compiled binaries, avoids slowing rotational HDD video scans with eager storyboard seeks, and leaves zero thumbnail clutter on user shares.

### Approach 2 (Rejected): `include_bytes!` Embedded ONNX + Eager Storyboards During Video Scan
- Embed `.onnx` weights into `syndirstat-core` via `include_bytes!` and generate storyboards for every matched video during `find_video_duplicates`.
- **Why rejected**: Multiplies ~4 MB of weights across 4 binaries (`+16 MB` uncompressed in the `all` SPK) and slows rotational HDD video scans with extra `ffmpeg` seeks for groups the user may never inspect.

---

## 5. Detailed Design

### 5.1 Streaming Bounded XZ / LZMA2 Decompression (`crates/syndirstat-core/src/archive.rs`)
- Replace `lzma-rs` in workspace `Cargo.toml` and `crates/syndirstat-core/Cargo.toml` with `lzma-rust2` (`Apache-2.0`, pure Rust, `default-features = false`, `features = ["std", "encoder", "xz"]` — or `encoder` enabled in `[dev-dependencies]` / features so unit tests can generate real LZMA/LZMA2/XZ test archives without external tools).
- **7z Encoded Headers (`decode_7z_encoded_header`)**:
  - Codec `[0x03, 0x01, 0x01]` (LZMA): Parse the 5-byte LZMA properties (`props[0]` lc/lp/pb, `props[1..5]` `dict_size`), reject any `dict_size` exceeding `max_ram_bytes.min(64 * 1024 * 1024)` (or reserve `dict_size` from `RamBudget`), wrap `packed` in `lzma_rust2::LzmaReader`, and read up to `unpack_len` bytes via `.take(unpack_len as u64 + 1)` (erroring if output exceeds `unpack_len`).
  - Codec `[0x21]` (LZMA2): Parse the 1-byte LZMA2 dictionary size property (`coder.props[0]`), validate/reserve dictionary size against `RamBudget` (capped at `max_ram_bytes.min(64 * 1024 * 1024)`), wrap `packed` in `lzma_rust2::Lzma2Reader`, and read strictly bounded `unpack_len` bytes — eliminating `LzAccumBuffer`'s `usize::MAX` unbounded accumulation.
- **`.tar.xz` / `.txz` Streaming (`stream_tar_xz`)**:
  - Inspect or cap XZ block dictionary memory (`mem_limit_kb` via `XzReader` or validate LZMA2 filter dictionary prop <= `max_ram_bytes`) and stream `XzReader::new(reader, ...)` directly into `stream_tar_entries` on the single reader thread! Because `XzReader` implements `std::io::Read` (pull-based!), we no longer even need the extra producer thread + `sync_channel` that push-based `lzma_rs::xz_decompress` required — cutting thread overhead and bounding decompression dictionary RAM strictly within `RamBudget`.
- **Unit Test**: Craft a high-ratio LZMA2/XZ stream whose uncompressed output or dictionary exceeds `max_archive_ram_mb` and assert it aborts cleanly without exceeding the memory cap.

### 5.2 `O_NOFOLLOW` + Post-Open `fstat` & Cross-Share Folder Move Hardening
- **`FIDEDUPERange` (`crates/syndirstat-core/src/platform.rs` & `remediate.rs`)**:
  - On Unix (`#[cfg(unix)]`), open both `keeper` and `target` in `real_dedupe_extents` using `OpenOptionsExt::custom_flags(libc::O_NOFOLLOW)`.
  - Immediately inspect `src_file.metadata()` and `dst_file.metadata()` (`fstat` on the open descriptors): verify `meta.file_type().is_file()`, verify `src_meta.len() == len && dst_meta.len() == len`, and pass expected `(keeper_dev, keeper_ino, target_dev, target_ino)` (or verify `src_meta` and `dst_meta` do not share `(dev, ino)`) before invoking `ioctl(FIDEDUPERange)`.
- **Authenticated Media Opens (`crates/syndirstatd/src/media.rs`)**:
  - Add a Unix helper `open_regular_nofollow(path: &Path) -> io::Result<(std::fs::File, std::fs::Metadata)>` that opens with `O_NOFOLLOW` and verifies `file.metadata()?.is_file()` (converting `tokio::fs::File::from_std(file)` for async video streaming and reading bounded bytes from the already-opened `File` handle for image previews). Compare post-open `(dev, ino)` against the `symlink_metadata` checked during `resolve_confined_media_path` so a mid-request file-to-symlink swap fails closed with `403`/`404`.
- **Cross-Device Folder Move (`copy_verify_remove_dir` in `crates/syndirstat-core/src/remediate.rs`)**:
  - Copy each source file using an explicit `O_NOFOLLOW` open + `io::copy` + `dst_file.sync_all()` + length check (and `sync_all()` parent directories on Unix where supported).
  - Before calling `fs::remove_dir_all(src)`, re-scan `src` with `collect_dir_user_files` and verify the exact `(relative_path, size, mtime_sec, mtime_nsec)` set is unchanged so any file newly dropped into `src` during the copy aborts deletion and preserves data.

### 5.3 End-to-End Streaming for `/api/snapshot`, `/api/history/{id}`, and `/api/export` (`crates/syndirstatd/src/server.rs`)
- Introduce a reusable `stream_blocking_writer<F>(content_type, extra_headers, writer_fn) -> Response`:
  - Creates `tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(8)` and a `BlockingChannelWriter` holding a `64 KiB` buffer (`Vec<u8>`) that flushes chunks via `tx.blocking_send(Ok(Bytes::from(...)))` (returning `io::ErrorKind::BrokenPipe` if the HTTP client disconnects early, immediately stopping serialization!).
  - Note on HTTP status vs streaming errors: validate snapshot existence and headers *before* returning `200 OK` with `Body::from_stream(ReceiverStream)` so `404` / `304 Not Modified` statuses remain 100% preserved.
- Refactor:
  - `write_snapshot_response`: streams `write_snapshot_json(&mut writer, &snap, max_children, false)` directly without allocating a multi-megabyte `Vec<u8>`.
  - `handle_export` (`format=json` and `format=csv`): refactor `build_csv_export` into `write_csv_export<W: io::Write>(w: &mut W, snap: &ScanSnapshot) -> io::Result<()>` and stream both CSV and full-tree JSON (`max_children = 0`) through `stream_blocking_writer`. Because `gzip_middleware` already uses `stream::unfold`, gzip compression streams end-to-end in 64 KiB chunks.

### 5.4 Settings UI Completion (`web/src/components/SettingsView.tsx` & `web/src/App.tsx`)
- Fix `DEFAULT_SETTINGS` in `web/src/App.tsx`: change `scan_dsm_internals` default from `false` to `true` to match `crates/syndirstat-core/src/models.rs` (`#[serde(default = "default_true")]`).
- Add two controls to the **Scanner behavior** panel in `web/src/components/SettingsView.tsx`:
  1. **Include DSM system folders** (`scan_dsm_internals: boolean` checkbox): `"Measure @eaDir, @docker, and #recycle for Bloat Radar"`
  2. **Stale file age (days)** (`stale_access_days: number` `<select>` or numeric input with presets `90 days`, `180 days`, `365 days` default, `730 days`): `"Mark untouched files as stale in Bloat Radar"`
- Ensure `execute_scan_task` (when `opts_override` is `None`) and `handle_bloat` pass `settings.scan_dsm_internals` and `settings.stale_access_days` consistently (verify `scanner.rs` / `server.rs` already thread both through `ScanOptions`, fixing any gap if present).

### 5.5 Scheduled Dedupe Digests (`syndirstat-core`, `syndirstatd`, `web/`)
- **Data Model (`ScanSchedule` in `models.rs` & `web/src/types/index.ts`)**:
  - Add backward-compatible optional fields to `ScanSchedule`:
    - `auto_dedupe_mode: Option<DedupeMode>` (`None` = disabled default; `Some(Exact | Image | Video | Archive)`)
    - `dedupe_alert_gb: f64` (`#[serde(default)]`, `0.0` = disabled; when `> 0.0` and webhook URL is configured, triggers an alert if `report.physical_reclaimable_bytes >= (dedupe_alert_gb * 1_073_741_824.0) as u64`. *Design call*: always use `physical_reclaimable_bytes` strictly and never fall back to `reclaimable_bytes`, because non-extent filesystems already populate `physical_reclaimable_bytes` with logical bytes whereas `0` indicates already-reflinked Btrfs extents or read-only virtual archive groups.)
    - `last_dedupe_groups: Option<u64>`
    - `last_dedupe_reclaimable_bytes: Option<u64>`
    - `last_dedupe_at: Option<String>`
    - `last_dedupe_note: String` (`#[serde(default, skip_serializing_if = "String::is_empty")]`, records non-fatal skip/warning notes such as `"Skipped: manual dedupe active"` or `"ffmpeg not available"`)
- **SQLite Schema Migration (`crates/syndirstat-core/src/db.rs`)**:
  - Add idempotent `ALTER TABLE schedules ADD COLUMN ...` migrations on startup (`auto_dedupe_mode TEXT DEFAULT ''`, `dedupe_alert_gb REAL NOT NULL DEFAULT 0`, `last_dedupe_groups INTEGER`, `last_dedupe_reclaimable_bytes INTEGER`, `last_dedupe_at TEXT DEFAULT ''`, `last_dedupe_note TEXT DEFAULT ''`), updating `list_schedules`, `save_schedule`, and schedule status updates.
- **Execution Flow (`crates/syndirstatd/src/server.rs`, `scheduler.rs`, & `alerts.rs`)**:
  - When a scheduled scan (`run_due_schedules` or `POST /api/schedules/{id}/run`) completes its filesystem snapshot and `schedule.auto_dedupe_mode` is `Some(mode)`:
    1. Acquire the dedupe execution slot. *Design call*: preserve `last_status` strictly within the existing `"ok" | "error" | "running"` CSS status token set used by `HistoryView.tsx`; if a manual user dedupe scan is running (or `find_*_duplicates` emits a non-fatal warning/error after a valid snapshot), keep `last_status = "ok"` and record the detail in `last_dedupe_note` so snapshot status dots never break.
    2. Run the selected tier (`Exact` / `Image` / `Video` / `Archive`) with default safe parameters (`min_size = 64 KiB` for exact/archive/image, `1 MiB` for video) in `spawn_blocking`, updating `state.latest_dedupe` and recording `last_dedupe_groups`, `last_dedupe_reclaimable_bytes` (`report.physical_reclaimable_bytes`), `last_dedupe_at`, and `last_dedupe_note` on the schedule row in SQLite.
    3. **Never** execute any deletion, `#recycle`, or reflink automatically.
    4. If `!settings.alerts.webhook_url.is_empty()` and `schedule.dedupe_alert_gb > 0.0` and `report.physical_reclaimable_bytes >= threshold`: send a dedicated second webhook POST (`event: "scheduled_dedupe_digest"`) via `alerts::send_dedupe_digest_with_local_policy(...)` (*Design call*: keep `storage_threshold` and `scheduled_dedupe_digest` as separate webhook events so existing `storage_threshold` consumers remain backward compatible) containing `root_path`, `mode`, `groups_count`, `physical_reclaimable_bytes`, `bloat_total_bytes`, and a concise human-readable `text` summary.
- **Schedules UI (`web/src/components/HistoryView.tsx`)**:
  - In the Schedule creation/list panel, add compact controls:
    - **Post-scan dedupe**: `Off` (default) | `Exact` | `Images` | `Videos` | `Archives`
    - **Alert above (GB)** (shown when Post-scan dedupe != `Off`): numeric input (`0` = no alert, e.g. `10` GB)
  - On each schedule row, display the latest dedupe badge when `last_dedupe_reclaimable_bytes != null` (e.g., `14.2 GB reclaimable · 38 groups`).

### 5.6 Video Storyboard Contact-Sheet Filmstrips (`syndirstat-core`, `syndirstatd`, `web/`)
- **SQLite Cache (`crates/syndirstat-core/src/db.rs`)**:
  - Create table `video_storyboards (path TEXT PRIMARY KEY, mtime_ns INTEGER NOT NULL, size INTEGER NOT NULL, frames INTEGER NOT NULL, duration_ms INTEGER NOT NULL, jpeg_blob BLOB NOT NULL)` (each 5-frame `800×90` JPEG @ quality 80 is ~12–25 KB).
  - Evict matching rows inside `invalidate_path_prefix` alongside `file_hashes`, `archive_entries`, and `media_signatures`.
- **Storyboard Generator (`crates/syndirstat-core/src/video_dedupe.rs`)**:
  - `pub fn generate_video_storyboard(path: &Path, frames: usize) -> Result<VideoStoryboard, String>` (`frames` clamped `3..=8`, default `5`):
    - Probe duration via `parse_ffmpeg_metadata` (or cached `media_signatures` `duration_ms`).
    - Sample `frames` evenly spaced timestamps (`t_i = duration * (i + 0.5) / frames`, e.g. `10%, 30%, 50%, 70%, 90%`; for very short `< 2s` clips or unknown duration, extract up to `frames` keyframes via `fps` / `-frames:v`).
    - Invoke bundled/system `ffmpeg` (`Command::new`, `-nostdin`, `-protocol_whitelist file`, `file:<OsString>`) to decode `frames` scaled RGB24 frames (`160×90` letterboxed with aspect-preserving pad `-vf scale=160:90:force_original_aspect_ratio=decrease,pad=160:90:(ow-iw)/2:(oh-ih)/2`, `-f rawvideo -pix_fmt rgb24`), stitch them horizontally in Rust into an `(frames * 160) × 90` `RgbImage`, and encode JPEG quality `80`.
    - Strictly cap `ffmpeg` stdout (`frames * 160 * 90 * 3 + 4096` bytes < `256 KiB`) and timeout (`15s`).
- **HTTP Endpoint (`crates/syndirstatd/src/media.rs`, wired in `server.rs`)**:
  - `GET /api/media/video/storyboard?path=...&frames=5` (authenticated):
    - Enforce `resolve_confined_media_path` + `open_regular_nofollow` + allowed video extension check.
    - Check SQLite `db.get_cached_video_storyboard(path, mtime_ns, size, frames)` first -> instant cache hit!
    - On cache miss, acquire `state.image_decode_semaphore` (2 permits) and run `generate_video_storyboard` in `spawn_blocking`, store in SQLite, and return `200 OK` (`Content-Type: image/jpeg`, `Cache-Control: private, max-age=600`, `X-Content-Type-Options: nosniff`, `X-Storyboard-Frames: 5`, `X-Storyboard-Duration-Ms: ...`).
    - Return `422 Unprocessable Entity` if `ffmpeg` is missing or the video cannot be decoded.
- **Web UI Integration (`DuplicatesView.tsx` & `DualVideoReviewer.tsx`)**:
  - **`DuplicatesView.tsx`**: On Video duplicate groups (when `mediaCaps?.ffmpeg_available !== false`), render a compact lazy-loaded `<img loading="lazy" src={getMediaVideoStoryboardUrl(keeper.path, 5)} />` filmstrip preview strip under the group header (gracefully hiding itself on `onError` if a corrupt video cannot render).
  - **`DualVideoReviewer.tsx`**: Render the 5-frame storyboard strip under each player (`left` and `right`). *Design call*: keep `DualVideoReviewer` always-synced (no extra Sync toggle); clicking frame `i` (`0..4`) on either strip computes `t = playerDuration * (i + 0.5) / 5`, seeks the clicked player to `t`, and seeks the partner player to `clamp(t - clickedBaseOffset + partnerBaseOffset, partnerBaseOffset, partnerDuration)` via the existing synchronized seek helper.

### 5.7 Bundled Quantized ONNX `MobileNetV3` Embeddings (`syndirstat-core`, `scripts/`, `packaging/`, `web/`)
- **Model Asset & Build Script (`scripts/fetch-onnx-model.sh`)**:
  - Add `scripts/fetch-onnx-model.sh` (invoked automatically by `scripts/build.sh` if `build/models/mobilenetv3.onnx` is absent, and cached in CI via `actions/cache@v4`):
    - Downloads a pinned, SHA-256-verified permissive (`Apache-2.0` / `BSD-3-Clause`) quantized `MobileNetV3-Small` feature-embedding ONNX model (~2.5–4.5 MB, opset 12–17, `1×3×224×224` float32 ImageNet-normalized input -> pooled feature vector / logits before or at the final projection, L2-normalized to a unit embedding vector).
    - Fallback offline generator or pinned GitHub/HuggingFace/ONNX Model Zoo URL with hard SHA-256 verification so tampered downloads always fail closed.
    - Document license attribution (`BSD-3-Clause` / `Apache-2.0`) in `THIRD_PARTY_LICENSES.txt` inside every SPK.
- **Packaging Locations & Discovery (`probe_onnx_model_path()` in `syndirstat-core`)**:
  - Bundle `mobilenetv3.onnx` into:
    - SPK (`x86_64`, `arm64`, `all`): `package/models/mobilenetv3.onnx` (resolved at `/var/packages/syn-dirstat/target/models/mobilenetv3.onnx` and `<exe_dir>/../models/mobilenetv3.onnx`)
    - Docker (`packaging/Dockerfile`): `/usr/local/share/syndirstat/models/mobilenetv3.onnx`
    - Local dev (`scripts/build.sh`): `build/models/mobilenetv3.onnx` (`<exe_dir>/../models/mobilenetv3.onnx` and `<exe_dir>/models/mobilenetv3.onnx`)
    - Custom override: `SYNDIRSTAT_ONNX_MODEL` env var or `<data_dir>/models/mobilenetv3.onnx`
  - Update `MediaCapabilities` (`onnx_model_available: bool`, plus `onnx_backend: Option<String>` e.g. `"mobilenetv3_onnx"` or `"spatial_hog_fallback"`).
- **Pure-Rust `tract-onnx` Inference (`crates/syndirstat-core/src/image_dedupe.rs`)**:
  - Add `tract-onnx` to `Cargo.toml` and immediately verify `cargo deny check licenses` and `cargo zigbuild --target {x86_64,aarch64}-unknown-linux-musl`.
  - Lazy singleton: `static ONNX_RUNNER: OnceLock<Option<Arc<OnnxEmbedder>>> = OnceLock::new();` — zero model parsing or RAM allocation until `ImageHashType::Cnn` is actually requested!
  - Preprocessing: resize EXIF-oriented image to `224×224` (`FilterType::Triangle`), convert RGB `[0..255]` to NCHW `(1, 3, 224, 224)` `f32` normalized with ImageNet mean `[0.485, 0.456, 0.406]` and std `[0.229, 0.224, 0.225]`.
  - Run `runnable.run(tvec!(tensor.into()))`, extract the penultimate pooled feature vector (`576`-D `MobileNetV3-Small` global-average-pooled features prior to the final 1000-class classifier head), L2-normalize it to unit length, and store it in `ParsedSignature::Cnn(Vec<f32>)` with `hash_type = "cnn_onnx"` in SQLite `media_signatures` (distinct from `"cnn"` spatial-HOG fallback so upgrading or adding an ONNX model never collides with old 128-D fallback blobs!).
  - *Design call on secondary SSIM gate*: When `cnn_onnx` is active, bypass pixel-aligned `32×32` `verify_thumbnail_pair` SSIM gating (relying directly on penultimate L2-normalized embedding cosine similarity with `similarity_pct` clamped `85.0..=100.0`, default `95.0`) so cropped, reframed, or aspect-shifted semantic duplicates match cleanly; retain `verify_thumbnail_pair` for `pHash`/`dHash`/`wHash`/`Haar` and the `spatial_hog` fallback.
  - Note on `tract` thread safety: `SimplePlan` (`TypedRunnableModel`) is `Send + Sync` and `run(&self, ...)` allocates per-invocation scratch state safely across Rayon threads without locks.
  - Fallback: If `mobilenetv3.onnx` is missing (e.g. running `cargo test` in minimal unit test dir without `build/models/`), `compute_cnn_embedding` automatically uses the built-in 128-D spatial color + HOG descriptor (and unit tests also explicitly test `OnnxEmbedder` against a real ONNX graph!).
- **Web UI Indicator (`DuplicatesView.tsx`)**:
  - When `Images` mode has `CNN` selected, show a subtle capability pill (`MobileNetV3 ONNX` when `mediaCaps?.onnx_model_available` is true, or `Spatial Color+HOG` fallback).

### 5.8 GitHub Actions CI & Multi-Arch Docker Acceleration (`.github/workflows/ci.yml`, `packaging/Dockerfile*`)
- **Why `v3.0.0` CI took 71 minutes**:
  1. `cargo install cargo-zigbuild cargo-deny --locked` compiled both tools from source (~9 min).
  2. No Cargo build cache (`Swatinem/rust-cache@v2` absent).
  3. `docker-ghcr` recompiled the entire Rust workspace + bundled SQLite C code + `tract-onnx` under **QEMU `linux/arm64` emulation** (~45+ min), duplicating the cross-compilation already finished in `verify-and-package`.
- **`v3.1.0` CI Pipeline (< 10 minutes)**:
  1. Replace `cargo install` with `taiki-e/install-action@v2` (`with: tool: cargo-zigbuild,cargo-deny` — installs prebuilt binaries in ~3s).
  2. Add `Swatinem/rust-cache@v2` caching `~/.cargo` and `target/`.
  3. Cache `build/bin/ffmpeg-{amd64,arm64}` AND `build/models/mobilenetv3.onnx` with `actions/cache@v4`.
  4. Upload `build/bin/syndirstat-{amd64,arm64}`, `build/bin/syndirstat-tui-{amd64,arm64}`, and `build/models/mobilenetv3.onnx` from `verify-and-package` via `actions/upload-artifact@v4`.
  5. Keep `packaging/Dockerfile` working for standalone local `docker build .`, AND add a slim `packaging/Dockerfile.ci` used by `docker-ghcr` that takes `ARG TARGETARCH` (`amd64` or `arm64`) on `FROM alpine:3.20`, runs `apk add --no-cache ca-certificates tzdata ffmpeg`, and `COPY`s the pre-built static `musl` `syndirstat-${TARGETARCH}`, `syndirstat-tui-${TARGETARCH}`, and `mobilenetv3.onnx` directly — zero QEMU Rust compilation!
  6. Trigger `verify-and-package` on feature branches / PRs too (keep `docker-ghcr` push gated to `main` pushes).

---

## 6. What Is Left to the Builder

- Exact choice of pinned permissive `MobileNetV3-Small` ONNX artifact URL + SHA-256 checksum (e.g., official ONNX Model Zoo / torchvision-exported `mobilenetv3_small` int8/fp32 <= 10 MB, verified `Apache-2.0` or `BSD-3-Clause`).
- Exact `lzma-rust2` minor version and feature flags, verified via `cargo deny check licenses` and `cargo zigbuild` on both `musl` targets.
- Minor layout spacing of the 5-frame video storyboard strip in `DuplicatesView.tsx` and `DualVideoReviewer.tsx`, keeping `milkweed.app` green styling and responsive narrow-screen wrapping intact.
- Bump all workspace/package/SPK/Docker/repo versions cleanly from `3.0.0` to `3.1.0` (`3.1.0-0001`).

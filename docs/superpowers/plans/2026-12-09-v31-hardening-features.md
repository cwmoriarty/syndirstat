# SynDirStat v3.1.0 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship SynDirStat `v3.1.0` combining streaming XZ/LZMA2 & `O_NOFOLLOW` hardening, end-to-end streaming `/api/snapshot` & `/api/export`, exposed scanner settings, scheduled dedupe webhook digests, SQLite-cached video storyboard filmstrips, bundled pure-Rust `tract-onnx` `MobileNetV3` photo embeddings, and sub-10-minute GitHub Actions CI.

**Architecture:** `syndirstat-core` replaces push-buffered `lzma-rs` with pull-streaming `lzma-rust2`, adds `O_NOFOLLOW` + `fstat` file-descriptor verification, lazily loads an external `mobilenetv3.onnx` package asset via `tract-onnx` (`OnceLock`), and generates 5-frame JPEG video storyboards via `ffmpeg` cached in SQLite. `syndirstatd` streams snapshot/export payloads through a bounded 64 KiB `BlockingChannelWriter`, runs optional post-scan scheduled dedupe passes with webhook digest alerts, and serves `/api/media/video/storyboard` behind the 2-permit decode semaphore. Packaging and CI bundle `mobilenetv3.onnx` into SPKs and Docker while reusing `cargo-zigbuild` `musl` binaries in `Dockerfile.ci` to eliminate QEMU `arm64` Rust compilation.

**Tech Stack:** Rust (`syndirstat-core`, `syndirstatd`, `syndirstat-tui`), `lzma-rust2` (`Apache-2.0`), `tract-onnx` (`MIT OR Apache-2.0`), `axum`, `rusqlite`, React 18 / TypeScript / Vite (`web/`), Zig `cargo-zigbuild` (`musl`), Alpine 3.20 Docker, GitHub Actions.

**Spec:** `docs/superpowers/specs/2026-12-08-v31-hardening-features-design.md`

## Global Constraints

- Export toolchain `PATH` in every shell session: `export PATH="/opt/homebrew/opt/rustup/bin:$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"`.
- License hygiene (`deny.toml`): strictly permissive crates only (`MIT`, `Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `MPL-2.0`, `BSL-1.0`, `CC0-1.0`, `Zlib`, `Unicode-3.0`); run `cargo deny check licenses` after every dependency change.
- Static Linux `musl` targets (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) must compile with `-D warnings` via `cargo zigbuild --workspace --all-targets`.
- Memory & I/O: idle daemon RSS `< 25 MB`, active scan/dedupe RSS `< 150 MB`, single-reader LBA-sorted queues on rotational HDD pools, zero `tract-onnx` loading until `ImageHashType::Cnn` executes.
- Safety: scheduled dedupe is report-and-alert only (never auto-deletes, recycles, or reflinks); `syn-dirstat-all-3.1.0.spk` `< 40 MB`; never modify `/Users/cwm/Documents/dev/cwmoriarty/README.md`.
- UI & Copy: `milkweed.app` green palette (`#2d6a4f` light / `#74c69d` dark), WCAG AA contrast, short plain language without buzzwords.

## Review Focus

1. **XZ / LZMA2 header claiming huge dictionary (> `max_archive_ram_mb`)**: `archive.rs` must reject oversized dictionary props before allocating the `lzma-rust2` ring buffer, recording a clean warning without OOM.
2. **Symlink swapped onto media or `FIDEDUPERange` path mid-request**: `O_NOFOLLOW` open must fail with `ELOOP` (mapped to `403 Forbidden` on `/api/media/*`) and post-open `fstat` `(dev, ino)` mismatch must abort before reading or running `ioctl`.
3. **New file dropped into a folder while cross-device `#recycle` copy is in flight**: `copy_verify_remove_dir` must detect the extra `(rel_path, size, mtime)` entry on post-copy rescan and return an error without calling `remove_dir_all(src)`.
4. **Upgrading an existing `v3.0.0` SQLite DB containing `cnn` 128-D spatial-HOG signatures**: `cnn_onnx` must cache under `hash_type = "cnn_onnx"` so cached 128-D blobs are never misinterpreted as 576-D `MobileNetV3` vectors.
5. **Scheduled scan finishes while a manual user dedupe scan is already running**: post-scan dedupe must skip without starting a second HDD reader, keep `last_status = "ok"`, and write `"Skipped: manual dedupe active"` to `last_dedupe_note`.

---

### File Structure

- `Cargo.toml`, `crates/syndirstat-core/Cargo.toml`: replace `lzma-rs` with `lzma-rust2`; add `tract-onnx`.
- `crates/syndirstat-core/src/archive.rs`: pull-based `XzReader`, `LzmaReader`, `Lzma2Reader` with `RamBudget` dictionary checks.
- `crates/syndirstat-core/src/platform.rs`, `crates/syndirstat-core/src/remediate.rs`: `O_NOFOLLOW` + `fstat` in `real_dedupe_extents` and `sync_all()` + post-copy directory snapshot verification in `copy_verify_remove_dir`.
- `crates/syndirstat-core/src/models.rs`: extend `ScanSchedule` (`auto_dedupe_mode`, `dedupe_alert_gb`, `last_dedupe_*`), `MediaCapabilities` (`onnx_backend`), and add `VideoStoryboard`.
- `crates/syndirstat-core/src/db.rs`: `schedules` column migrations + `video_storyboards` table, CRUD, and `invalidate_path_prefix` eviction.
- `crates/syndirstat-core/src/image_dedupe.rs`: lazy `OnceLock` `tract-onnx` `MobileNetV3` embedder (`cnn_onnx` 576-D L2-normalized features bypassing 32×32 SSIM gate) with 128-D fallback.
- `crates/syndirstat-core/src/video_dedupe.rs`: `probe_onnx_model_path()`, `generate_video_storyboard(path, frames)`.
- `scripts/fetch-onnx-model.sh`: downloads/verifies permissive `mobilenetv3.onnx` (`SHA-256` pinned) into `build/models/mobilenetv3.onnx`.
- `crates/syndirstatd/src/media.rs`: `open_regular_nofollow`, `GET /api/media/video/storyboard`.
- `crates/syndirstatd/src/scheduler.rs`, `crates/syndirstatd/src/alerts.rs`, `crates/syndirstatd/src/server.rs`: `BlockingChannelWriter` streaming for `/api/snapshot`, `/api/history/{id}`, and `/api/export`; scheduled post-scan dedupe runner + `scheduled_dedupe_digest` webhook.
- `web/src/types/index.ts`, `web/src/api/client.ts`, `web/src/App.tsx`, `web/src/components/SettingsView.tsx`, `web/src/components/HistoryView.tsx`, `web/src/components/DuplicatesView.tsx`, `web/src/components/DualVideoReviewer.tsx`: settings toggles, schedule digest controls/badges, video storyboard strips + click-to-seek, ONNX capability pill.
- `packaging/Dockerfile`, `packaging/Dockerfile.ci`, `packaging/INFO.template`, `scripts/build.sh`, `scripts/package.sh`, `scripts/update-repo.sh`, `.github/workflows/ci.yml`, `README.md`, `docs/`: `v3.1.0` packaging and fast CI.

---

### Task 1: Bounded Streaming XZ/LZMA2 (`lzma-rust2`), `O_NOFOLLOW` + `fstat`, and Safe Cross-Device Folder Move

**Files:**
- Modify: `Cargo.toml`, `crates/syndirstat-core/Cargo.toml`
- Modify: `crates/syndirstat-core/src/archive.rs`
- Modify: `crates/syndirstat-core/src/platform.rs`
- Modify: `crates/syndirstat-core/src/remediate.rs`

**Interfaces:**
- Produces:
  - `syndirstat_core::platform::open_regular_nofollow(path: &Path, write: bool) -> std::io::Result<(std::fs::File, std::fs::Metadata)>`

- [ ] **Step 1: Swap `lzma-rs` for `lzma-rust2` in `Cargo.toml` and `crates/syndirstat-core/Cargo.toml` and write failing archive/TOCTOU tests**

Add `lzma-rust2 = { version = "0.16", default-features = false, features = ["std", "encoder", "xz"] }` (use latest `0.16.x` / `0.15.x` on crates.io supporting `XzReader`, `LzmaReader`, `Lzma2Reader`, `XzWriter`, `LzmaWriter`), remove `lzma-rs`, and add three unit tests:
1. `archive::tests::lzma2_and_xz_oversized_dict_rejected_within_ram_budget`: crafts a 7z LZMA2 encoded header (`props = [38]` -> 256 MiB dict) and an `.xz` stream exceeding `max_archive_ram_mb = 4`, asserting `find_archive_duplicates` returns `Ok` with warnings and zero panic/OOM.
2. `platform::tests::open_regular_nofollow_rejects_symlink`: creates a file and symlink in `tempdir()`, asserting `open_regular_nofollow(&symlink, false)` fails with `Err`.
3. `remediate::tests::copy_verify_remove_dir_aborts_if_new_file_appears_mid_copy`: exercises `copy_verify_remove_dir` (via an injected hook or test seam after copy before verify) where a new file is written into `src` before final verification, asserting `Err` is returned and `src` is NOT deleted.

- [ ] **Step 2: Run tests and license check to verify setup**

Run: `cargo deny check licenses && cargo test -p syndirstat-core lzma2_and_xz_oversized_dict_rejected_within_ram_budget`
Expected: `licenses ok`; compilation/test fails until `archive.rs`, `platform.rs`, and `remediate.rs` are updated.

- [ ] **Step 3: Implement bounded `lzma-rust2` streaming in `archive.rs` and `O_NOFOLLOW` / folder-move guards in `platform.rs` & `remediate.rs`**

- In `archive.rs`:
  - `decode_7z_encoded_header`: decode 5-byte LZMA (`[0x03, 0x01, 0x01]`) and 1-byte LZMA2 (`[0x21]`) dictionary sizes, reserve `dict_size` against `RamBudget` (rejecting if `dict_size > max_ram_bytes`), and read via `LzmaReader` / `Lzma2Reader` capped to `unpack_len` bytes (`take(unpack_len as u64 + 1)`).
  - `stream_tar_xz`: stream pull-based `XzReader::new_with_mem_limit(reader, mem_limit_kb)` directly into `stream_tar_entries` on the single worker thread (removing the extra producer thread + `sync_channel`). Update unit test helpers to compress via `lzma_rust2` writers.
- In `platform.rs`:
  - Export `pub fn open_regular_nofollow(path: &Path, write: bool) -> io::Result<(File, fs::Metadata)>` using `OpenOptionsExt::custom_flags(libc::O_NOFOLLOW)` on Unix and checking `file.metadata()?.file_type().is_file()`.
  - Update `real_dedupe_extents` to open `keeper` (`write=false`) and `target` (`write=true`) via `open_regular_nofollow`, verifying `src_meta.len() == len`, `dst_meta.len() == len`, and `(src_dev, src_ino) != (dst_dev, dst_ino)` before `ioctl(FIDEDUPERange)`.
- In `remediate.rs`:
  - Update `copy_verify_remove_dir` to open each source file via `open_regular_nofollow(src_file, false)`, call `dst_file.sync_all()`, and re-run `collect_dir_user_files(src)` comparing `(rel_path, size, mtime_sec, mtime_nsec)` against the initial snapshot before `fs::remove_dir_all(src)`.

- [ ] **Step 4: Run tests, clippy, and Linux `musl` check**

Run: `cargo test -p syndirstat-core && cargo clippy -p syndirstat-core --all-targets -- -D warnings && RUSTFLAGS="-D warnings" cargo zigbuild -p syndirstat-core --target x86_64-unknown-linux-musl`
Expected: PASS (0 warnings, all tests green).

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock crates/syndirstat-core
git commit -m "fix(core): stream XZ/LZMA2 via lzma-rust2 and add O_NOFOLLOW/fstat guards"
```

---

### Task 2: SQLite v3.1 Migrations & Bundled Pure-Rust `tract-onnx` `MobileNetV3` Embeddings

**Files:**
- Create: `scripts/fetch-onnx-model.sh`
- Modify: `Cargo.toml`, `crates/syndirstat-core/Cargo.toml`
- Modify: `crates/syndirstat-core/src/models.rs`
- Modify: `crates/syndirstat-core/src/db.rs`
- Modify: `crates/syndirstat-core/src/video_dedupe.rs`
- Modify: `crates/syndirstat-core/src/image_dedupe.rs`

**Interfaces:**
- Produces:
  - `ScanSchedule` new fields (`models.rs`):
    - `pub auto_dedupe_mode: Option<DedupeMode>`
    - `pub dedupe_alert_gb: f64`
    - `pub last_dedupe_groups: Option<u64>`
    - `pub last_dedupe_reclaimable_bytes: Option<u64>`
    - `pub last_dedupe_at: Option<String>`
    - `pub last_dedupe_note: String`
  - `MediaCapabilities` new field (`models.rs`):
    - `pub onnx_backend: String` (`"mobilenetv3_onnx"` or `"spatial_hog_fallback"`)
  - `VideoStoryboard` (`models.rs`):
    - `pub struct VideoStoryboard { pub frames: u8, pub duration_ms: u64, pub jpeg_bytes: Vec<u8> }`
  - `Database` methods (`db.rs`):
    - `pub fn get_cached_video_storyboard(&self, path: &str, mtime_ns: i128, size: u64, frames: u8) -> Result<Option<VideoStoryboard>, DbError>`
    - `pub fn put_cached_video_storyboard(&self, path: &str, mtime_ns: i128, size: u64, sb: &VideoStoryboard) -> Result<(), DbError>`
  - `syndirstat_core::video_dedupe::probe_onnx_model_path() -> Option<PathBuf>`

- [ ] **Step 1: Add `tract-onnx`, create `scripts/fetch-onnx-model.sh`, and write failing DB & ONNX unit tests**

1. Add `tract-onnx` to `Cargo.toml` and `crates/syndirstat-core/Cargo.toml`; run `cargo deny check licenses`.
2. Create `scripts/fetch-onnx-model.sh`: downloads a permissive (`BSD-3-Clause` / `Apache-2.0`) `MobileNetV3-Small` 576-D feature-extractor ONNX model (`1×3×224×224` float32 input -> penultimate pooled `[1, 576]` float32 output, quantized/compact `< 6 MB`) into `build/models/mobilenetv3.onnx` with pinned `SHA-256` verification (or generates/exports deterministically from pinned weights verified by `SHA-256`). Run `./scripts/fetch-onnx-model.sh` to populate `build/models/mobilenetv3.onnx`.
3. Add failing tests:
   - `db::tests::migrates_v30_schedules_and_caches_video_storyboards_with_prefix_invalidation`: verifies `ALTER TABLE schedules` preserves existing rows, round-trips `auto_dedupe_mode` / `dedupe_alert_gb` / `last_dedupe_*`, round-trips `video_storyboards`, and evicts `video_storyboards` on `invalidate_path_prefix`.
   - `image_dedupe::tests::onnx_mobilenetv3_matches_cropped_photo_and_separates_cache_key_from_spatial_hog`: sets `SYNDIRSTAT_ONNX_MODEL` to `build/models/mobilenetv3.onnx`, pre-populates a 128-D `"cnn"` row in SQLite to verify zero cache-key collision with `"cnn_onnx"`, and verifies an original photo and a cropped/reframed copy match under `ImageHashType::Cnn` while an unrelated image does not.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p syndirstat-core migrates_v30_schedules_and_caches_video_storyboards`
Expected: FAIL (missing methods/fields).

- [ ] **Step 3: Implement v3.1 models, SQLite migrations, and lazy `tract-onnx` `MobileNetV3` inference**

- `models.rs`: add the `ScanSchedule` fields (with `#[serde(default)]`), `MediaCapabilities.onnx_backend`, and `VideoStoryboard`.
- `db.rs`:
  - Run idempotent column checks (`PRAGMA table_info(schedules)`) adding `auto_dedupe_mode`, `dedupe_alert_gb`, `last_dedupe_groups`, `last_dedupe_reclaimable_bytes`, `last_dedupe_at`, `last_dedupe_note`.
  - Create `video_storyboards (path TEXT PRIMARY KEY, mtime_ns TEXT NOT NULL, size INTEGER NOT NULL, frames INTEGER NOT NULL, duration_ms INTEGER NOT NULL, jpeg_blob BLOB NOT NULL)` (using the same `mtime_ns` storage convention as `media_signatures`), implement `get_cached_video_storyboard` / `put_cached_video_storyboard`, and delete matching prefix rows in `invalidate_path_prefix`.
- `video_dedupe.rs`:
  - Export `pub fn probe_onnx_model_path() -> Option<PathBuf>` checking in order: `SYNDIRSTAT_ONNX_MODEL`, `<exe_dir>/models/mobilenetv3.onnx`, `<exe_dir>/../models/mobilenetv3.onnx`, `/var/packages/syn-dirstat/target/models/mobilenetv3.onnx`, `/usr/local/share/syndirstat/models/mobilenetv3.onnx`, `build/models/mobilenetv3.onnx`.
  - Populate `onnx_model_available` and `onnx_backend` (`"mobilenetv3_onnx"` vs `"spatial_hog_fallback"`).
- `image_dedupe.rs`:
  - Load `OnnxEmbedder` lazily via `OnceLock` (or reload when `SYNDIRSTAT_ONNX_MODEL` changes in tests via path-keyed cache) using `tract_onnx::onnx().model_for_path(...)?.with_input_fact(0, f32::fact([1, 3, 224, 224]).into())?.into_optimized()?.into_runnable()?`.
  - When `OnnxEmbedder` is available and `params.hash_type == ImageHashType::Cnn`: preprocess `224×224` RGB with ImageNet mean/std into `[1, 3, 224, 224]`, L2-normalize the output vector, store under SQLite `hash_type = "cnn_onnx"`, and bypass `verify_thumbnail_pair` (32×32 pixel-aligned SSIM) during `VpTree` matching. Fall back cleanly to 128-D `"cnn"` + `verify_thumbnail_pair` when no `.onnx` file is found.

- [ ] **Step 4: Run tests, clippy, license check, and `musl` build**

Run: `cargo deny check licenses && cargo test -p syndirstat-core && cargo clippy -p syndirstat-core --all-targets -- -D warnings && RUSTFLAGS="-D warnings" cargo zigbuild -p syndirstat-core --target x86_64-unknown-linux-musl`
Expected: PASS (`licenses ok`, all core tests green, `musl` target compiles cleanly).

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock scripts/fetch-onnx-model.sh crates/syndirstat-core .gitignore
git commit -m "feat(core): add v3.1 SQLite migrations and pure-Rust tract-onnx MobileNetV3 embeddings"
```

---

### Task 3: Video Storyboard Generator & Authenticated `/api/media/video/storyboard` + `O_NOFOLLOW` Media Opens

**Files:**
- Modify: `crates/syndirstat-core/src/video_dedupe.rs`
- Modify: `crates/syndirstatd/src/media.rs`
- Modify: `crates/syndirstatd/src/server.rs`

**Interfaces:**
- Consumes: `open_regular_nofollow` (Task 1), `VideoStoryboard` & `Database::{get,put}_cached_video_storyboard` (Task 2).
- Produces:
  - `syndirstat_core::video_dedupe::generate_video_storyboard(path: &Path, frames: u8, known_duration_ms: Option<u64>) -> Result<VideoStoryboard, String>`
  - `GET /api/media/video/storyboard?path=<string>&frames=<3..=8>` -> `200 OK` (`image/jpeg`, `X-Storyboard-Frames`, `X-Storyboard-Duration-Ms`) or `403`/`404`/`422`.

- [ ] **Step 1: Write failing unit & daemon integration tests for storyboards and `O_NOFOLLOW` media opens**

1. In `crates/syndirstat-core/src/video_dedupe.rs`:
   - `stitch_storyboard_frames_builds_expected_jpeg_dimensions`: feeds 5 synthetic `160×90×3` RGB24 buffers into the stitching helper and verifies decoded JPEG dimensions are `800×90`.
2. In `crates/syndirstatd/src/server.rs` (integration tests):
   - `media_storyboard_serves_cached_jpeg_and_rejects_traversal_and_symlinks`: seeds a cached `VideoStoryboard` in `state.db` for a confined `.mp4` file, asserts `GET /api/media/video/storyboard?path=...&frames=5` returns `200` `image/jpeg` with `X-Storyboard-Frames: 5` and `X-Content-Type-Options: nosniff`, asserts a symlink inside the scan root pointing to another file is rejected (`403`) by `open_regular_nofollow` / confinement, and asserts uncached decode without `ffmpeg` (or corrupt `.mp4`) returns `422`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p syndirstatd media_storyboard_serves_cached_jpeg`
Expected: FAIL (`404` / missing function).

- [ ] **Step 3: Implement `generate_video_storyboard`, `open_regular_nofollow` media hardening, and `GET /api/media/video/storyboard`**

- In `video_dedupe.rs`:
  - Implement `generate_video_storyboard(path: &Path, frames: u8, known_duration_ms: Option<u64>) -> Result<VideoStoryboard, String>`: clamp `frames` to `3..=8` (default `5`), probe duration if `known_duration_ms` is `None`, extract `frames` `160×90` letterboxed RGB24 frames across `t_i = duration * (i + 0.5) / frames` (or single-pass `fps` filter for `< 2s` clips) using `run_ffmpeg_bounded` (`-nostdin`, `-protocol_whitelist file`, `file:<OsString>`, 256 KiB stdout cap, 15s timeout), stitch horizontally into `(frames * 160) × 90` `RgbImage`, and encode JPEG quality `80`.
- In `media.rs` & `server.rs`:
  - Harden `handle_media_image` and `handle_media_video` to open files via `syndirstat_core::platform::open_regular_nofollow(&canon, false)` and verify post-open `(dev, ino)` matches the metadata checked during `resolve_confined_media_path`.
  - Add `pub async fn handle_media_video_storyboard` in `media.rs` and wire `.route("/api/media/video/storyboard", get(media::handle_media_video_storyboard))` in `server.rs`: checks confinement + `open_regular_nofollow` + video extension, serves SQLite cache hit immediately, or acquires `state.image_decode_semaphore` and runs `generate_video_storyboard` in `spawn_blocking`, persisting the result in SQLite.

- [ ] **Step 4: Run workspace tests and clippy**

Run: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/syndirstat-core/src/video_dedupe.rs crates/syndirstatd/src/media.rs crates/syndirstatd/src/server.rs
git commit -m "feat(media): add SQLite-cached video storyboard endpoint and O_NOFOLLOW media opens"
```

---

### Task 4: End-to-End Streaming `/api/snapshot` & `/api/export` + Scheduled Dedupe Digests & Webhooks

**Files:**
- Modify: `crates/syndirstatd/src/alerts.rs`
- Modify: `crates/syndirstatd/src/scheduler.rs`
- Modify: `crates/syndirstatd/src/server.rs`

**Interfaces:**
- Consumes: extended `ScanSchedule` (`auto_dedupe_mode`, `dedupe_alert_gb`, `last_dedupe_*`) from Task 2.
- Produces:
  - `alerts::send_dedupe_digest_with_local_policy(webhook_url: &str, root_path: &str, mode: DedupeMode, groups_count: usize, physical_reclaimable_bytes: u64, bloat_total_bytes: u64, allow_local: bool) -> Result<(), String>`
  - `scheduler::ScheduledRunOutcome { pub dedupe_groups: Option<u64>, pub dedupe_reclaimable_bytes: Option<u64>, pub dedupe_at: Option<String>, pub dedupe_note: String }`
  - Streaming HTTP responses on `GET /api/snapshot`, `GET /api/scan/latest`, `GET /api/history/{id}`, and `GET /api/export?format=json|csv`.

- [ ] **Step 1: Write failing integration tests for streaming snapshot/export, scheduled dedupe digests, and active-dedupe conflict skip**

Add tests in `crates/syndirstatd/src/server.rs`:
1. `streaming_snapshot_and_export_deliver_valid_gzip_and_plain_json_and_csv`: requests `/api/snapshot`, `/api/export?format=json`, and `/api/export?format=csv` both with and without `Accept-Encoding: gzip`, verifying valid JSON/CSV payloads and headers.
2. `scheduled_scan_runs_auto_dedupe_persists_metrics_and_fires_digest_webhook`: creates a mock local HTTP webhook (`allow_local_webhooks = true`), saves a schedule with `auto_dedupe_mode: Some(DedupeMode::Exact)` and `dedupe_alert_gb: 0.00001`, triggers the schedule on a directory with duplicate files, and asserts:
   - `GET /api/schedules` returns `last_status == "ok"`, `last_dedupe_groups == Some(1)`, `last_dedupe_reclaimable_bytes > 0`, and non-empty `last_dedupe_at`.
   - Webhook received `event == "scheduled_dedupe_digest"` with `physical_reclaimable_bytes > 0`.
3. `scheduled_dedupe_skips_cleanly_when_manual_dedupe_is_active`: sets `state.dedupe_running` active before triggering a scheduled scan with `auto_dedupe_mode: Some(DedupeMode::Exact)`, asserting snapshot completes with `last_status == "ok"` and `last_dedupe_note == "Skipped: manual dedupe active"`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p syndirstatd scheduled_scan_runs_auto_dedupe`
Expected: FAIL.

- [ ] **Step 3: Implement `BlockingChannelWriter` streaming and scheduled post-scan dedupe digests**

- In `server.rs`:
  - Implement `BlockingChannelWriter` (64 KiB chunk buffer flushing `Bytes` over `tokio::sync::mpsc::channel::<Result<Bytes, io::Error>>(8)` into `Body::from_stream`) and wire `write_snapshot_response` and `handle_export` (`write_csv_export` + `write_snapshot_json`) through it.
  - Ensure `execute_scan_task` passes `settings.scan_dsm_internals` and `settings.stale_access_days` into `ScanOptions` even when `opts_override` is `None`.
- In `alerts.rs`:
  - Add `send_dedupe_digest_with_local_policy` sending JSON `{ "event": "scheduled_dedupe_digest", "app": "SynDirStat", "root_path": ..., "mode": ..., "groups_count": ..., "physical_reclaimable_bytes": ..., "bloat_total_bytes": ..., "text": ... }`.
- In `scheduler.rs` & `server.rs`:
  - Update `RunScanFn` to `Arc<dyn Fn(ScanSchedule) -> Pin<Box<dyn Future<Output = Result<ScheduledRunOutcome, String>> + Send>> + Send + Sync>`.
  - After a scheduled scan succeeds, if `sched.auto_dedupe_mode` is `Some(mode)`: try to acquire `dedupe_running` (`compare_exchange`); if busy, return `ScheduledRunOutcome` with `dedupe_note: "Skipped: manual dedupe active"`. Otherwise run the selected dedupe tier in `spawn_blocking` (never executing remediation!), cache in `latest_dedupe`, fire `send_dedupe_digest_with_local_policy` if `dedupe_alert_gb > 0.0` and `report.physical_reclaimable_bytes >= threshold_bytes` (strictly `physical_reclaimable_bytes`), and return `ScheduledRunOutcome` so `scheduler.rs` persists `last_dedupe_*` atomically alongside `last_status = "ok"`.

- [ ] **Step 4: Run workspace tests, clippy, and `musl` build**

Run: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && RUSTFLAGS="-D warnings" cargo zigbuild --workspace --all-targets --target x86_64-unknown-linux-musl`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/syndirstatd
git commit -m "feat(daemon): stream snapshot/export bodies and add scheduled dedupe webhook digests"
```

---

### Task 5: Web UI Settings, Schedule Digest Controls, Video Storyboard Filmstrips & ONNX Pill

**Files:**
- Modify: `web/src/types/index.ts`
- Modify: `web/src/api/client.ts`
- Modify: `web/src/App.tsx`
- Modify: `web/src/components/SettingsView.tsx`
- Modify: `web/src/components/HistoryView.tsx`
- Modify: `web/src/components/DuplicatesView.tsx`
- Modify: `web/src/components/DualVideoReviewer.tsx`
- Modify: `web/src/index.css`

**Interfaces:**
- Consumes:
  - `GET /api/media/video/storyboard?path=...&frames=5` (Task 3)
  - `GET /api/media/capabilities` -> `onnx_model_available`, `onnx_backend` (Task 2)
  - `ScanSchedule` fields `auto_dedupe_mode`, `dedupe_alert_gb`, `last_dedupe_groups`, `last_dedupe_reclaimable_bytes`, `last_dedupe_at`, `last_dedupe_note` (Tasks 2 & 4)
  - `AppSettings` fields `scan_dsm_internals` (default `true`), `stale_access_days` (default `365`)
- Produces:
  - `getMediaVideoStoryboardUrl(path: string, frames?: number): string` in `web/src/api/client.ts`

- [ ] **Step 1: Update TypeScript types, API client, and `App.tsx` defaults**

- `web/src/types/index.ts`: add `onnx_backend?: string` to `MediaCapabilities`; add `auto_dedupe_mode?: DedupeMode | null`, `dedupe_alert_gb?: number`, `last_dedupe_groups?: number | null`, `last_dedupe_reclaimable_bytes?: number | null`, `last_dedupe_at?: string | null`, `last_dedupe_note?: string` to `ScanSchedule`.
- `web/src/api/client.ts`: export `getMediaVideoStoryboardUrl(path: string, frames = 5): string`.
- `web/src/App.tsx`: set `scan_dsm_internals: true` in `DEFAULT_SETTINGS` (matching `models.rs`).

- [ ] **Step 2: Add Scanner Settings (`SettingsView.tsx`) and Schedule Digest Controls (`HistoryView.tsx`)**

- `SettingsView.tsx`: add **Include DSM system folders** checkbox (`scan_dsm_internals`) and **Stale file age** select (`90`, `180`, `365`, `730` days -> `stale_access_days`) inside the Scanner panel.
- `HistoryView.tsx`: add **Post-scan dedupe** select (`Off` | `Exact` | `Images` | `Videos` | `Archives`) and **Alert above (GB)** numeric input (`dedupe_alert_gb`, visible when mode != `Off`) to the schedule form; display a compact badge on schedule rows showing `formatBytes(s.last_dedupe_reclaimable_bytes) + ' reclaimable · ' + s.last_dedupe_groups + ' groups'` (and `s.last_dedupe_note` when non-empty).

- [ ] **Step 3: Add ONNX Capability Pill & Video Storyboards (`DuplicatesView.tsx`, `DualVideoReviewer.tsx`, `index.css`)**

- `DuplicatesView.tsx`:
  - When `mode === 'image'` and `imageHashType === 'cnn'`, render a compact capability badge (`MobileNetV3 ONNX` when `mediaCaps?.onnx_model_available`, else `Spatial Color+HOG`).
  - On Video duplicate groups (when `mediaCaps?.ffmpeg_available !== false`), render a lazy 5-frame storyboard filmstrip `<img loading="lazy" src={getMediaVideoStoryboardUrl(keeper.path, 5)} />` below the group header that hides cleanly on `onError`.
- `DualVideoReviewer.tsx`:
  - Render the 5-frame clickable storyboard filmstrip under both left and right players; clicking frame `i` (`0..4`) computes `t = playerDuration * (i + 0.5) / 5`, seeks the clicked player to `t`, and seeks the partner player to `clamp(t - clickedBaseOffset + partnerBaseOffset, partnerBaseOffset, partnerDuration)`.

- [ ] **Step 4: Build Web UI and run Rust embedded-asset tests**

Run: `cd /Users/cwm/Documents/dev/SynDirStat/web && npm run build && cd .. && cargo test -p syndirstatd embedded_web_dist`
Expected: `tsc && vite build` exits 0 with 0 TypeScript errors; `embedded_web_dist` passes.

- [ ] **Step 5: Commit**

```bash
git add web
git commit -m "feat(web): add DSM scanner settings, schedule dedupe digests, video storyboards, and ONNX badge"
```

---

### Task 6: `v3.1.0` Packaging, Bundled ONNX Asset in SPK/Docker, Fast CI (`Dockerfile.ci`), and Docs

**Files:**
- Create: `packaging/Dockerfile.ci`
- Modify: `Cargo.toml`, `web/package.json`
- Modify: `scripts/build.sh`, `scripts/package.sh`, `scripts/update-repo.sh`, `publish-to-github.sh`
- Modify: `packaging/Dockerfile`, `packaging/docker-compose.yml`, `packaging/INFO.template`, `cloudflare-worker/worker.js`
- Modify: `.github/workflows/ci.yml`
- Modify: `README.md`, `docs/architecture.md`, `docs/community-repo.md`, `docs/dsm-guide.md`

**Interfaces:**
- Consumes: `scripts/fetch-onnx-model.sh` (`build/models/mobilenetv3.onnx`) from Task 2, updated Web UI from Task 5.
- Produces: `syn-dirstat-{x86_64,arm64,all}-3.1.0.spk` (`< 40 MB`), `packaging/Dockerfile.ci`, updated `packages.json` / `repository/` / `index.html`.

- [ ] **Step 1: Bump version to `3.1.0` (`3.1.0-0001`) and bundle `mobilenetv3.onnx` into `scripts/build.sh`, `scripts/package.sh`, and `packaging/Dockerfile`**

- Bump `3.0.0` -> `3.1.0` across `Cargo.toml`, `web/package.json`, `packaging/INFO.template`, `packaging/docker-compose.yml`, `scripts/package.sh`, `scripts/update-repo.sh`, `publish-to-github.sh`, `cloudflare-worker/worker.js`, `README.md`, and `docs/`.
- `scripts/build.sh`: invoke `./scripts/fetch-onnx-model.sh` if `build/models/mobilenetv3.onnx` is missing.
- `scripts/package.sh`: copy `build/models/mobilenetv3.onnx` into `package/models/mobilenetv3.onnx` for `x86_64`, `arm64`, and `all` SPKs, and append `MobileNetV3-Small` permissive license attribution to `package/THIRD_PARTY_LICENSES.txt`.
- `packaging/Dockerfile`: copy/fetch `mobilenetv3.onnx` to `/usr/local/share/syndirstat/models/mobilenetv3.onnx`.

- [ ] **Step 2: Create `packaging/Dockerfile.ci` and accelerate `.github/workflows/ci.yml`**

- Create `packaging/Dockerfile.ci` (`FROM alpine:3.20`, `ARG TARGETARCH`, `apk add --no-cache ca-certificates tzdata ffmpeg`, `COPY` pre-built `syndirstat-${TARGETARCH}` -> `/usr/local/bin/syndirstatd`, `syndirstat-tui-${TARGETARCH}` -> `/usr/local/bin/syndirstat-tui`, and `mobilenetv3.onnx` -> `/usr/local/share/syndirstat/models/mobilenetv3.onnx`).
- Update `.github/workflows/ci.yml`:
  - Trigger `verify-and-package` on all branch pushes and PRs (`docker-ghcr` remains `if: github.event_name == 'push' && github.ref == 'refs/heads/main'`).
  - Use `taiki-e/install-action@v2` (`tool: cargo-zigbuild,cargo-deny`) instead of `cargo install`.
  - Add `Swatinem/rust-cache@v2`.
  - Cache `build/models/mobilenetv3.onnx` alongside `build/bin/ffmpeg-*`.
  - Verify `models/mobilenetv3.onnx` exists inside every generated `.spk` `package.tgz`.
  - Upload `build/bin/syndirstat-*` and `build/models/mobilenetv3.onnx` as a workflow artifact and build `ghcr.io/cwmoriarty/syndirstat:3.1.0` & `:latest` in `docker-ghcr` using `packaging/Dockerfile.ci` (zero QEMU Rust compilation).

- [ ] **Step 3: Build full `v3.1.0` artifacts and run full verification gate**

Run:
```bash
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo deny check licenses
cargo test --workspace
RUSTFLAGS="-D warnings" cargo zigbuild --workspace --all-targets --target x86_64-unknown-linux-musl
./scripts/build.sh
./scripts/package.sh
./scripts/update-repo.sh
```
Expected: All commands exit 0; `syn-dirstat-all-3.1.0.spk` `< 40 MB` and contains `bin/syndirstat`, `bin/syndirstat-tui`, `bin/ffmpeg`, `models/mobilenetv3.onnx`, and `THIRD_PARTY_LICENSES.txt`.

- [ ] **Step 4: Commit**

```bash
git add -A
git commit -m "chore(release): package SynDirStat v3.1.0 with bundled ONNX model and accelerated CI"
```

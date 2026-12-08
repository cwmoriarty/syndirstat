# SynDirStat v3.0.0 Design Specification (Milestones 2 & 3)

- **Date:** 2026-12-07
- **Status:** Approved (Design #1 — Unified `syndirstat-core` Multi-Tier Engine + Trimmed Decoder-Only Static `ffmpeg`)
- **Target Version:** `3.0.0` (`3.0.0-0001` DSM 7 SPK + `ghcr.io/cwmoriarty/syndirstat:3.0.0`)

---

## 1. Scope

Completes all five deduplication tiers and both user interfaces on top of the `v2.0.0` Rust workspace:

1. **Tier 4 — Zero-Extraction Archive X-Ray (`crates/syndirstat-core/src/archive.rs`)**:
   - `archive_mode`: `whole_only` | `header_crc_xray` (default) | `deep_stream`; `nested_depth`: `0..=3` (default `1`); `max_archive_ram_mb`: default `256`.
   - **Stage A (`header_crc_xray`)**: Clean-room zero-decompression central header parsing for `.zip` (ZIP32 + ZIP64), `.7z` (uncompressed/LZMA header metadata + CRC streams), and `.rar` (RAR4 + RAR5 file headers) extracting `(entry_path, uncompressed_size, crc32)`. Lazily computes `CRC32` of unpacked NAS files through `IoScheduler` only when `unpacked.size == entry.uncompressed_size`.
   - **Stage B (`deep_stream`)**: Streaming bounded-memory indexer for `.tar`, `.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`, `.tar.xz`/`.txz`, `.tar.zst`/`.tzst`, and nested archives (`0..=3`), persisting `ratarmount`-style SQLite sidecars (`archive_entries`) in local SQLite WAL.
   - **Remediation Safety**: Inner archive members (`archive.zip::path/file`) carry `virtual_archive_entry: true` and are never directly unlinked; only real filesystem files (unpacked duplicates or 100%-redundant archives) are eligible remediation targets.

2. **Interactive `Ratatui` SSH TUI (`crates/syndirstat-tui`)**:
   - Preserves existing `scan` and `dedupe` CLI subcommands (`--dry-run` default).
   - Adds interactive `tui <path>` mode (`ratatui` + `crossterm`) with:
     - `ncdu`-style directory & treemap bar drill-down (`Enter`/`Right`, `Backspace`/`Left`, `s` sort, `b` Bloat Radar).
     - `Dupster`-style multi-mode duplicate reviewer (`1` Exact, `2` Images, `3` Videos, `4` Archives), Spacebar target toggle (enforcing `>= 1` unselected keeper), `a` Keep-Rule auto-select, `p` dry-run True Space Freed preview, and `x` safe `#recycle` / `FIDEDUPERange` execution with confirmation.

3. **Tier 2 — Perceptual Image Similarity & Defect Guard (`crates/syndirstat-core/src/image_dedupe.rs`)**:
   - Parameters: `hash_type`: `pHash` (default) | `dHash` | `wHash` | `Haar` | `CNN`; `hash_bits`: `64` | `256` (default); `similarity_pct`: `85..=100` (default `95`); `flag_corrupt_jpeg`: default `true`.
   - **Defect Guard**: Inspects JPEG SOI/EOI markers, premature truncation, decode errors, and 8x8 blockiness; flags broken images (`corrupt: true`, `defect_reason`) so `KeepPolicy` never picks a corrupt file over an intact one.
   - **EXIF & Quality Ranking**: Applies EXIF orientation `1..=8` before hashing and extracts `(width, height, lossless, exif_timestamp, exif_fields)` for `KeepPolicy`.
   - **Algorithms & Indexes**: `pHash` (2D-DCT), `dHash` (gradient), `wHash` (Haar LL band) with `Lanczos3` resize indexed in a `BK-Tree` with proportional Hamming radius; `Haar` multi-scale YIQ top-40 wavelet signature; `CNN` cosine similarity via optional local ONNX model or built-in multi-scale L2-normalized spatial color/gradient descriptor indexed in a `VPTree`. Secondary normalized thumbnail MSE/SSIM check eliminates false positives. Signatures persist in SQLite `media_signatures`.

4. **Tier 3 — Perceptual Video & Partial Sub-Clip Detection (`crates/syndirstat-core/src/video_dedupe.rs`)**:
   - Parameters: `duration_tolerance_pct`: `5.0`, `cut_ends`: `true`, `enable_partial_clips`: `false`, `min_clip_ratio_pct`: `10.0`, `audio_sim_pct`: `80.0`, `hwaccel`: `auto` (default) | `vaapi` | `qsv` | `none`.
   - **Bundled `ffmpeg` Resolver**: Resolves `<exe_dir>/ffmpeg` first, then `$PATH` / DSM / SynoCommunity paths; parses duration, streams, resolution, codec, and bitrate directly from `ffmpeg` (eliminating a duplicate `ffprobe` binary). Probes `/dev/dri` + `ffmpeg -hwaccels` for `vaapi` / `qsv` with software fallback.
   - **3D-DCT + `cut_ends` + Sub-Clip Audio Alignment**: Keyframe-only decode (`-skip_frame nokey`), 3D-DCT temporal hash + multi-frame `pHash`/`SSIM` (with `cut_ends` 5% trim on videos `>= 30s`), and clean-room 12-band chroma audio fingerprinting over raw mono 11025 Hz PCM + cross-correlation sequence alignment outputting `clip_offset_secs`.

5. **Daemon API & Web UI (`crates/syndirstatd`, `web/`)**:
   - Multi-tier `POST /api/duplicates` (`mode: exact | image | video | archive`), `GET /api/media/capabilities`, `GET /api/media/image?path=...` (authenticated, snapshot-scoped path guard, EXIF-oriented preview), `GET /api/media/video?path=...` (HTTP `Range` `206 Partial Content` streaming with path guard).
   - Web UI (`web/`): Mode tabs in `DuplicatesView.tsx`, **Image Diff Loupe** (`ImageDiffLoupe.tsx` — synced pan/zoom, EXIF/resolution/defect badges, false-color pixel difference canvas), and **Dual Video Reviewer** (`DualVideoReviewer.tsx` — synced side-by-side HTML5 `<video>` players seeking automatically to `clip_offset_secs`).

6. **Packaging (`packaging/`, `scripts/`)**:
   - Bundles a trimmed decoder-only static LGPLv2.1 `ffmpeg` binary (`--disable-gpl --disable-encoders --disable-network`) for `x86_64` and `aarch64` into DSM 7 `.spk` (`3.0.0-0001`) and installs `ffmpeg` in `packaging/Dockerfile` (`ghcr.io/cwmoriarty/syndirstat:3.0.0`).

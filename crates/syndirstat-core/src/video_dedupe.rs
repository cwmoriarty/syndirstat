use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::db::Database;
use crate::dedupe::{
    ExpectedFileMeta, FileEntry, ReadFailure, collect_matching_files, compare_file_preference,
    inspect_cached_extent, verify_file_lstat,
};
use crate::image_dedupe::{BitHash, BkTree};
use crate::io_sched::{Cancelled, IoScheduler, ScheduledFile};
use crate::models::{
    DedupeGroupKind, DedupeMode, DedupeProgress, DuplicateGroup, DuplicateItem, DuplicateReport,
    HashAlgo, HwAccelMode, MediaCapabilities, MediaSignatureRow, ScanSnapshot, VideoDedupeParams,
    VideoStoryboard,
};
use crate::platform::{ExtentSummary, PlatformOps};
use crate::remediate::{KeepPolicy, apply_keep_policy};
use crate::volumes::lexical_clean;

const DB_BATCH_SIZE: usize = 100;
const KEYFRAME_SIDE: usize = 16;
const KEYFRAME_BYTES: usize = KEYFRAME_SIDE * KEYFRAME_SIDE;
const MAX_KEYFRAMES: usize = 256;
const TEMPORAL_SLICES: usize = 8;
const SLICE_SIDE: usize = 8;
const SLICE_BYTES: usize = SLICE_SIDE * SLICE_SIDE;

const MAX_STDERR_BYTES: usize = 256 * 1024;
const MAX_RAWVIDEO_BYTES: usize = 8 * 1024 * 1024;
const MAX_PCM_BYTES: usize = 32 * 1024 * 1024;
const FFMPEG_DECODE_TIMEOUT: Duration = Duration::from_secs(45);

const STORYBOARD_TILE_WIDTH: u32 = 160;
const STORYBOARD_TILE_HEIGHT: u32 = 90;
const STORYBOARD_MIN_FRAMES: u8 = 3;
const STORYBOARD_MAX_FRAMES: u8 = 8;
const STORYBOARD_DEFAULT_FRAMES: u8 = 5;
const STORYBOARD_JPEG_QUALITY: u8 = 80;
const STORYBOARD_MAX_STDOUT_BYTES: usize = 256 * 1024;
const STORYBOARD_TIMEOUT: Duration = Duration::from_secs(15);

const AUDIO_SAMPLE_RATE: u32 = 11_025;
const CHROMA_HOP_SECS: f32 = 0.25;
const CHROMA_WIN_SAMPLES: usize = 4096;
const MAX_AUDIO_DECODE_SECS: u32 = 1440;

const VIDEO_SIG_MAGIC: &[u8; 4] = b"SDSV";
const VIDEO_SIG_VERSION: u8 = 1;

const FFMPEG_FALLBACK_PATHS: &[&str] = &[
    "/var/packages/ffmpeg7/target/bin/ffmpeg",
    "/var/packages/ffmpeg/target/bin/ffmpeg",
    "/usr/local/bin/ffmpeg",
    "/usr/bin/ffmpeg",
    "/opt/homebrew/bin/ffmpeg",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoMetadata {
    pub duration_ms: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub codec: Option<String>,
    pub bitrate: Option<u32>,
    pub has_video: bool,
    pub has_audio: bool,
    pub corrupt: bool,
    pub corrupt_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct VideoSignature {
    dct_hash: BitHash,
    slice_hashes: [u64; TEMPORAL_SLICES],
    slice_thumbs: [[u8; SLICE_BYTES]; TEMPORAL_SLICES],
    chroma: Vec<[f32; 12]>,
    has_chroma: bool,
}

#[derive(Debug, Clone)]
struct ProcessedVideo {
    file: FileEntry,
    meta: VideoMetadata,
    sig: Option<VideoSignature>,
}

struct BoundedOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug)]
enum SubprocessError {
    SpawnFailed,
    TimedOut,
    Cancelled,
}

/// Probes bundled and system `ffmpeg`, hardware accelerators (`/dev/dri/renderD128` +
/// `ffmpeg -hwaccels`), and optional local ONNX model availability.
pub fn probe_media_capabilities() -> MediaCapabilities {
    probe_media_capabilities_for(HwAccelMode::Auto)
}

fn probe_media_capabilities_for(hwaccel_mode: HwAccelMode) -> MediaCapabilities {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    let fallbacks: Vec<&Path> = FFMPEG_FALLBACK_PATHS.iter().map(Path::new).collect();

    let onnx_model_available =
        cfg!(feature = "onnx") && probe_onnx_model_path_with_exe(exe_dir.as_deref()).is_some();
    let onnx_backend = if onnx_model_available {
        "mobilenetv3_onnx"
    } else {
        "spatial_hog_fallback"
    }
    .to_string();
    let dri_available = Path::new("/dev/dri/renderD128").exists();
    let candidates =
        collect_ffmpeg_candidates_in(exe_dir.as_deref(), path_env.as_deref(), &fallbacks);

    let mut first_runnable: Option<(PathBuf, Vec<String>)> = None;
    let mut selected: Option<(PathBuf, Vec<String>)> = None;

    for cand in candidates {
        if !is_runnable_ffmpeg(&cand) {
            continue;
        }
        let hwaccels = probe_ffmpeg_hwaccels(&cand);
        if first_runnable.is_none() {
            first_runnable = Some((cand.clone(), hwaccels.clone()));
        }
        if !dri_available || hwaccel_mode == HwAccelMode::None {
            selected = Some((cand, hwaccels));
            break;
        }
        let supports_requested = match hwaccel_mode {
            HwAccelMode::Vaapi => hwaccels.iter().any(|h| h == "vaapi"),
            HwAccelMode::Qsv => hwaccels.iter().any(|h| h == "qsv"),
            HwAccelMode::Auto => hwaccels.iter().any(|h| h == "vaapi" || h == "qsv"),
            HwAccelMode::None => true,
        };
        if supports_requested {
            selected = Some((cand, hwaccels));
            break;
        }
    }

    let Some((ff_path, hwaccels)) = selected.or(first_runnable) else {
        return MediaCapabilities {
            ffmpeg_available: false,
            ffmpeg_path: None,
            hwaccels: Vec::new(),
            vaapi: false,
            qsv: false,
            onnx_model_available,
            onnx_backend,
        };
    };

    let vaapi = dri_available && hwaccels.iter().any(|h| h == "vaapi");
    let qsv = dri_available && hwaccels.iter().any(|h| h == "qsv");

    MediaCapabilities {
        ffmpeg_available: true,
        ffmpeg_path: Some(ff_path.to_string_lossy().into_owned()),
        hwaccels,
        vaapi,
        qsv,
        onnx_model_available,
        onnx_backend,
    }
}

/// Discovers the bundled or overridden `MobileNetV3` ONNX model path, if present.
pub fn probe_onnx_model_path() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    probe_onnx_model_path_with_exe(exe_dir.as_deref())
}

fn probe_onnx_model_path_with_exe(exe_dir: Option<&Path>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(raw) = std::env::var_os("SYNDIRSTAT_ONNX_MODEL")
        && !raw.is_empty()
    {
        candidates.push(PathBuf::from(raw));
    }
    if let Some(dir) = exe_dir {
        candidates.push(dir.join("models").join("mobilenetv3.onnx"));
        candidates.push(dir.join("..").join("models").join("mobilenetv3.onnx"));
    }
    candidates.push(PathBuf::from(
        "/var/packages/syn-dirstat/target/models/mobilenetv3.onnx",
    ));
    candidates.push(PathBuf::from(
        "/usr/local/share/syndirstat/models/mobilenetv3.onnx",
    ));
    candidates.push(PathBuf::from("build/models/mobilenetv3.onnx"));
    candidates.into_iter().find(|p| p.is_file())
}

fn collect_ffmpeg_candidates_in(
    exe_dir: Option<&Path>,
    path_env: Option<&OsStr>,
    fallbacks: &[&Path],
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = exe_dir {
        out.push(dir.join("ffmpeg"));
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            out.push(dir.join("ffmpeg-amd64"));
        }
        if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
            out.push(dir.join("ffmpeg-arm64"));
        }
    }

    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            out.push(dir.join("ffmpeg"));
        }
    }

    for &fb in fallbacks {
        out.push(fb.to_path_buf());
    }
    out
}

fn find_ffmpeg_binary() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    let fallbacks: Vec<&Path> = FFMPEG_FALLBACK_PATHS.iter().map(Path::new).collect();
    find_ffmpeg_binary_in(exe_dir.as_deref(), path_env.as_deref(), &fallbacks)
}

fn find_ffmpeg_binary_in(
    exe_dir: Option<&Path>,
    path_env: Option<&OsStr>,
    fallbacks: &[&Path],
) -> Option<PathBuf> {
    collect_ffmpeg_candidates_in(exe_dir, path_env, fallbacks)
        .into_iter()
        .find(|cand| is_runnable_ffmpeg(cand))
}

fn is_runnable_ffmpeg(path: &Path) -> bool {
    if !is_executable_file(path) {
        return false;
    }
    Command::new(path)
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|st| st.success())
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file())
}

fn probe_ffmpeg_hwaccels(ffmpeg_path: &Path) -> Vec<String> {
    let cancel = AtomicBool::new(false);
    let args = [
        OsStr::new("-hide_banner"),
        OsStr::new("-nostdin"),
        OsStr::new("-hwaccels"),
    ];
    let Ok(out) = run_ffmpeg_bounded(
        ffmpeg_path,
        &args,
        64 * 1024,
        64 * 1024,
        Duration::from_secs(5),
        &cancel,
    ) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    parse_hwaccels_output(&text)
}

/// Parses `ffmpeg -hide_banner -hwaccels` output into normalized accelerator names.
pub fn parse_hwaccels_output(output: &str) -> Vec<String> {
    let mut in_list = false;
    let mut methods = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("Hardware acceleration methods:") {
            in_list = true;
            continue;
        }
        if in_list {
            let lower = trimmed.to_ascii_lowercase();
            if !methods.contains(&lower) {
                methods.push(lower);
            }
        }
    }
    methods
}

/// Generates a horizontal `(frames * 160) × 90` JPEG contact-sheet storyboard for a video.
pub fn generate_video_storyboard(
    path: &Path,
    frames: u8,
    known_duration_ms: Option<u64>,
) -> Result<VideoStoryboard, String> {
    let ffmpeg_path = find_ffmpeg_binary().ok_or_else(|| {
        "ffmpeg not found; video storyboard generation requires bundled or system ffmpeg"
            .to_string()
    })?;
    generate_video_storyboard_with_ffmpeg(&ffmpeg_path, path, frames, known_duration_ms)
}

fn generate_video_storyboard_with_ffmpeg(
    ffmpeg_path: &Path,
    path: &Path,
    frames: u8,
    known_duration_ms: Option<u64>,
) -> Result<VideoStoryboard, String> {
    let frames = if frames == 0 {
        STORYBOARD_DEFAULT_FRAMES
    } else {
        frames.clamp(STORYBOARD_MIN_FRAMES, STORYBOARD_MAX_FRAMES)
    };

    crate::platform::open_regular_nofollow(path, false)
        .map_err(|e| format!("unable to open video file safely: {e}"))?;

    let file_uri = canonical_file_uri(path);
    let cancel = AtomicBool::new(false);
    let deadline = Instant::now() + STORYBOARD_TIMEOUT;

    let remaining_budget = |deadline: Instant| -> Result<Duration, String> {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            Err("ffmpeg storyboard generation timed out".to_string())
        } else {
            Ok(rem)
        }
    };

    let (duration_ms, tile_w, tile_h) = if let Some(dur) = known_duration_ms.filter(|&d| d > 0) {
        let (tw, th) = compute_storyboard_tile_dims(None, None);
        (Some(dur), tw, th)
    } else {
        let probe_args = [
            OsStr::new("-hide_banner"),
            OsStr::new("-nostdin"),
            OsStr::new("-protocol_whitelist"),
            OsStr::new("file"),
            OsStr::new("-i"),
            file_uri.as_os_str(),
        ];
        let probe_out = run_ffmpeg_bounded(
            ffmpeg_path,
            &probe_args,
            64 * 1024,
            MAX_STDERR_BYTES,
            remaining_budget(deadline)?,
            &cancel,
        )
        .map_err(|e| format!("ffmpeg metadata probe failed: {e:?}"))?;

        let probe_stderr = String::from_utf8_lossy(&probe_out.stderr);
        let meta = parse_ffmpeg_metadata(&probe_stderr);
        if !meta.has_video {
            return Err(meta
                .corrupt_reason
                .unwrap_or_else(|| "no video stream detected".to_string()));
        }
        let (tw, th) = compute_storyboard_tile_dims(meta.width, meta.height);
        (meta.duration_ms, tw, th)
    };
    let frame_bytes = (tile_w as usize) * (tile_h as usize) * 3;
    let target_count = usize::from(frames);

    let mut extracted: Vec<Vec<u8>> = Vec::with_capacity(target_count);
    if let Some(dur_ms) = duration_ms.filter(|&d| d >= 2_000) {
        let scale_str = format!("scale={tile_w}:{tile_h}");
        let per_frame_cap = STORYBOARD_MAX_STDOUT_BYTES.min(frame_bytes + 4096);
        for i in 0..target_count {
            let Ok(rem) = remaining_budget(deadline) else {
                break;
            };
            let t_secs = (dur_ms as f64 / 1000.0) * (i as f64 + 0.5) / (target_count as f64);
            let ss_str = format!("{t_secs:.3}");
            let args = [
                OsStr::new("-hide_banner"),
                OsStr::new("-nostdin"),
                OsStr::new("-protocol_whitelist"),
                OsStr::new("file"),
                OsStr::new("-ss"),
                OsStr::new(&ss_str),
                OsStr::new("-i"),
                file_uri.as_os_str(),
                OsStr::new("-an"),
                OsStr::new("-sn"),
                OsStr::new("-dn"),
                OsStr::new("-vf"),
                OsStr::new(&scale_str),
                OsStr::new("-frames:v"),
                OsStr::new("1"),
                OsStr::new("-f"),
                OsStr::new("rawvideo"),
                OsStr::new("-pix_fmt"),
                OsStr::new("rgb24"),
                OsStr::new("-"),
            ];
            if let Ok(out) = run_ffmpeg_bounded(
                ffmpeg_path,
                &args,
                per_frame_cap,
                MAX_STDERR_BYTES,
                rem,
                &cancel,
            ) && out.status.success()
                && out.stdout.len() >= frame_bytes
            {
                extracted.push(out.stdout[..frame_bytes].to_vec());
            }
        }
    }

    if extracted.is_empty() {
        let fps_val = match duration_ms {
            Some(ms) if ms > 0 => (f64::from(frames) / (ms as f64 / 1000.0)).max(0.5),
            _ => 1.0,
        };
        let vf_fps = format!("fps={fps_val:.4},scale={tile_w}:{tile_h}");
        let frames_str = frames.to_string();
        let single_pass_cap = (target_count * frame_bytes + 4096).min(384 * 1024);

        let args_fps = [
            OsStr::new("-hide_banner"),
            OsStr::new("-nostdin"),
            OsStr::new("-protocol_whitelist"),
            OsStr::new("file"),
            OsStr::new("-i"),
            file_uri.as_os_str(),
            OsStr::new("-an"),
            OsStr::new("-sn"),
            OsStr::new("-dn"),
            OsStr::new("-vf"),
            OsStr::new(&vf_fps),
            OsStr::new("-frames:v"),
            OsStr::new(&frames_str),
            OsStr::new("-f"),
            OsStr::new("rawvideo"),
            OsStr::new("-pix_fmt"),
            OsStr::new("rgb24"),
            OsStr::new("-"),
        ];
        if let Ok(rem) = remaining_budget(deadline)
            && let Ok(out) = run_ffmpeg_bounded(
                ffmpeg_path,
                &args_fps,
                single_pass_cap,
                MAX_STDERR_BYTES,
                rem,
                &cancel,
            )
            && out.status.success()
        {
            for chunk in out.stdout.chunks_exact(frame_bytes).take(target_count) {
                extracted.push(chunk.to_vec());
            }
        }

        if extracted.is_empty() {
            let vf_plain = format!("scale={tile_w}:{tile_h}");
            let args_plain = [
                OsStr::new("-hide_banner"),
                OsStr::new("-nostdin"),
                OsStr::new("-protocol_whitelist"),
                OsStr::new("file"),
                OsStr::new("-i"),
                file_uri.as_os_str(),
                OsStr::new("-an"),
                OsStr::new("-sn"),
                OsStr::new("-dn"),
                OsStr::new("-vf"),
                OsStr::new(&vf_plain),
                OsStr::new("-frames:v"),
                OsStr::new(&frames_str),
                OsStr::new("-f"),
                OsStr::new("rawvideo"),
                OsStr::new("-pix_fmt"),
                OsStr::new("rgb24"),
                OsStr::new("-"),
            ];
            let out = run_ffmpeg_bounded(
                ffmpeg_path,
                &args_plain,
                single_pass_cap,
                MAX_STDERR_BYTES,
                remaining_budget(deadline)?,
                &cancel,
            )
            .map_err(|e| format!("ffmpeg storyboard decode failed: {e:?}"))?;
            if out.status.success() {
                for chunk in out.stdout.chunks_exact(frame_bytes).take(target_count) {
                    extracted.push(chunk.to_vec());
                }
            }
        }
    }

    if extracted.is_empty() {
        return Err("failed to decode any video frames for storyboard".to_string());
    }

    let padded_frames: Vec<Vec<u8>> = if extracted.len() == target_count {
        extracted
    } else {
        (0..target_count)
            .map(|i| {
                let src_idx = i * extracted.len() / target_count;
                extracted[src_idx].clone()
            })
            .collect()
    };

    let jpeg_bytes = stitch_storyboard_frames(&padded_frames, tile_w, tile_h)?;
    Ok(VideoStoryboard {
        frames,
        duration_ms: duration_ms.unwrap_or(0),
        jpeg_bytes,
    })
}

fn compute_storyboard_tile_dims(src_w: Option<u32>, src_h: Option<u32>) -> (u32, u32) {
    let (Some(w), Some(h)) = (src_w, src_h) else {
        return (STORYBOARD_TILE_WIDTH, STORYBOARD_TILE_HEIGHT);
    };
    if w == 0 || h == 0 {
        return (STORYBOARD_TILE_WIDTH, STORYBOARD_TILE_HEIGHT);
    }
    let (tw, th) = if u64::from(w) * u64::from(STORYBOARD_TILE_HEIGHT)
        >= u64::from(STORYBOARD_TILE_WIDTH) * u64::from(h)
    {
        let scaled_h =
            (f64::from(h) * f64::from(STORYBOARD_TILE_WIDTH) / f64::from(w)).round() as u32;
        (STORYBOARD_TILE_WIDTH, scaled_h)
    } else {
        let scaled_w =
            (f64::from(w) * f64::from(STORYBOARD_TILE_HEIGHT) / f64::from(h)).round() as u32;
        (scaled_w, STORYBOARD_TILE_HEIGHT)
    };
    let even_w = (tw & !1).clamp(2, STORYBOARD_TILE_WIDTH);
    let even_h = (th & !1).clamp(2, STORYBOARD_TILE_HEIGHT);
    (even_w, even_h)
}

/// Stitches `tile_w × tile_h` RGB24 frames horizontally into a `(frames * 160) × 90`
/// letterboxed contact-sheet JPEG (quality 80).
pub fn stitch_storyboard_frames(
    frames: &[Vec<u8>],
    tile_w: u32,
    tile_h: u32,
) -> Result<Vec<u8>, String> {
    if frames.is_empty() {
        return Err("no frames to stitch into storyboard".to_string());
    }
    if tile_w == 0
        || tile_w > STORYBOARD_TILE_WIDTH
        || tile_h == 0
        || tile_h > STORYBOARD_TILE_HEIGHT
    {
        return Err(format!(
            "invalid storyboard tile dimensions {tile_w}x{tile_h}"
        ));
    }
    let expected_len = (tile_w as usize)
        .checked_mul(tile_h as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| "storyboard tile size overflow".to_string())?;

    let total_w = (frames.len() as u32)
        .checked_mul(STORYBOARD_TILE_WIDTH)
        .ok_or_else(|| "storyboard canvas width overflow".to_string())?;
    let mut canvas = image::RgbImage::new(total_w, STORYBOARD_TILE_HEIGHT);
    let x_off = (STORYBOARD_TILE_WIDTH - tile_w) / 2;
    let y_off = (STORYBOARD_TILE_HEIGHT - tile_h) / 2;

    for (idx, frame_bytes) in frames.iter().enumerate() {
        if frame_bytes.len() != expected_len {
            return Err(format!(
                "storyboard frame {idx} byte length mismatch: expected {expected_len}, got {}",
                frame_bytes.len()
            ));
        }
        let tile = image::ImageBuffer::<image::Rgb<u8>, &[u8]>::from_raw(
            tile_w,
            tile_h,
            frame_bytes.as_slice(),
        )
        .ok_or_else(|| "failed to view raw RGB24 storyboard tile".to_string())?;
        let tile_x = (idx as u32) * STORYBOARD_TILE_WIDTH + x_off;
        image::imageops::replace(&mut canvas, &tile, i64::from(tile_x), i64::from(y_off));
    }

    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    let enc =
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, STORYBOARD_JPEG_QUALITY);
    canvas
        .write_with_encoder(enc)
        .map_err(|e| format!("storyboard jpeg encode failed: {e}"))?;
    Ok(out)
}

/// Runs Tier 3 perceptual video deduplication and optional audio sub-clip alignment.
pub fn find_video_duplicates(
    cancel: &AtomicBool,
    snap: &ScanSnapshot,
    params: &VideoDedupeParams,
    db: Option<&Database>,
    platform: &dyn PlatformOps,
    on_progress: impl Fn(DedupeProgress) + Send + Sync,
) -> Result<DuplicateReport, String> {
    let caps = probe_media_capabilities_for(params.hwaccel);
    find_video_duplicates_with_caps(cancel, snap, params, db, platform, &caps, on_progress)
}

pub(crate) fn find_video_duplicates_with_caps(
    cancel: &AtomicBool,
    snap: &ScanSnapshot,
    params: &VideoDedupeParams,
    db: Option<&Database>,
    platform: &dyn PlatformOps,
    caps: &MediaCapabilities,
    on_progress: impl Fn(DedupeProgress) + Send + Sync,
) -> Result<DuplicateReport, String> {
    let started = Instant::now();
    let mut report = DuplicateReport {
        snapshot_id: snap.id.clone(),
        root_path: snap.root_path.clone(),
        scope_path: params.scope_path.clone(),
        min_size_bytes: params.min_size,
        hash_algo: HashAlgo::Blake3,
        mode: DedupeMode::Video,
        ..Default::default()
    };

    if check_cancelled(cancel, "filtering", 0, 0, 0, "", &on_progress) {
        return Err("video deduplication cancelled".to_string());
    }

    let Some(ffmpeg_path_str) = caps
        .ffmpeg_path
        .as_deref()
        .filter(|_| caps.ffmpeg_available)
    else {
        report.warnings.push(
            "ffmpeg not found; video deduplication requires bundled or system ffmpeg".to_string(),
        );
        on_progress(DedupeProgress {
            stage: "complete".to_string(),
            active: false,
            ..Default::default()
        });
        return Ok(report);
    };
    let ffmpeg_path = Path::new(ffmpeg_path_str);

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
    let min_size = params.min_size;
    let (examined, scoped_files) = collect_matching_files(
        &snap.tree,
        &scan_root,
        params.scope_path.as_deref(),
        params.ignore_eadir,
        params.include_recycle,
        |name_bytes, size| size >= min_size && size > 0 && is_video_name_bytes(name_bytes),
    );
    report.files_examined = examined;

    let mut candidates: Vec<FileEntry> = Vec::new();
    for mut f in scoped_files {
        if check_cancelled(cancel, "filtering", 0, 0, 0, "", &on_progress) {
            return Err("video deduplication cancelled".to_string());
        }
        if path_has_dsm_internal(&f.path) || !is_video_extension(&f.path) {
            continue;
        }
        if f.scan_size < params.min_size || f.scan_size == 0 {
            continue;
        }
        if !verify_file_lstat(&mut f) {
            continue;
        }
        candidates.push(f);
    }

    // Collapse hardlink siblings by (dev, ino) so each underlying inode is decoded once.
    let mut by_inode: HashMap<(u64, u64), Vec<FileEntry>> = HashMap::new();
    let mut inode_allocated: HashMap<(u64, u64), u64> = HashMap::new();
    for f in candidates {
        let key = (f.lstat_dev, f.lstat_ino);
        inode_allocated
            .entry(key)
            .and_modify(|a| *a = (*a).max(f.allocated))
            .or_insert(f.allocated);
        by_inode.entry(key).or_default().push(f);
    }

    let mut unique_videos: Vec<FileEntry> = Vec::with_capacity(by_inode.len());
    for (_, mut members) in by_inode {
        members.sort_by(compare_file_preference);
        unique_videos.push(members.into_iter().next().expect("non-empty group"));
    }

    on_progress(DedupeProgress {
        stage: "inspecting".to_string(),
        files_total: unique_videos.len() as u64,
        active: true,
        ..Default::default()
    });

    let hash_type_key = video_cache_hash_type(params.cut_ends);
    let mut processed: Vec<ProcessedVideo> = Vec::with_capacity(unique_videos.len());
    let mut uncached_items: Vec<(
        ScheduledFile,
        ExpectedFileMeta,
        FileEntry,
        Option<ProcessedVideo>,
    )> = Vec::new();

    // Single-lock SQLite batch preload for warm-cache video deduplication.
    let mut cached_map: HashMap<String, MediaSignatureRow> = if let Some(database) = db {
        let owned_keys: Vec<(String, i64, u64)> = unique_videos
            .iter()
            .map(|f| {
                (
                    f.path.to_string_lossy().into_owned(),
                    combine_mtime_ns(f.scan_mtime_sec, f.scan_mtime_nsec),
                    f.scan_size,
                )
            })
            .collect();
        let key_refs: Vec<(&str, i64, u64)> = owned_keys
            .iter()
            .map(|(p, m, s)| (p.as_str(), *m, *s))
            .collect();
        database
            .get_cached_media_signatures_batch(&key_refs, "video", hash_type_key, 64)
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    for f in unique_videos {
        if check_cancelled(cancel, "inspecting", 0, 0, 0, "", &on_progress) {
            return Err("video deduplication cancelled".to_string());
        }
        let path_str = f.path.to_string_lossy();
        if let Some(cached) = cached_map.remove(path_str.as_ref()) {
            let meta = VideoMetadata {
                duration_ms: cached.duration_ms,
                width: cached.width,
                height: cached.height,
                codec: cached.codec.clone(),
                bitrate: cached.bitrate,
                has_video: !cached.signature_blob.is_empty(),
                has_audio: cached.exif_fields != 0,
                corrupt: cached.corrupt,
                corrupt_reason: cached.corrupt_reason.clone(),
            };
            if cached.signature_blob.is_empty() && cached.corrupt {
                processed.push(ProcessedVideo {
                    file: f,
                    meta,
                    sig: None,
                });
                continue;
            }
            if let Some(sig) = decode_video_signature_blob(&cached.signature_blob) {
                let need_audio = params.enable_partial_clips && meta.has_audio && !sig.has_chroma;
                if !need_audio {
                    processed.push(ProcessedVideo {
                        file: f,
                        meta,
                        sig: Some(sig),
                    });
                    continue;
                }
                let sched = ScheduledFile {
                    path: f.path.clone(),
                    dev: f.lstat_dev,
                    ino: f.lstat_ino,
                    size: f.scan_size,
                };
                let expected = ExpectedFileMeta {
                    node_id: f.node_id,
                    size: f.scan_size,
                    mtime_sec: f.scan_mtime_sec,
                    mtime_nsec: f.scan_mtime_nsec,
                };
                let existing = ProcessedVideo {
                    file: f.clone(),
                    meta,
                    sig: Some(sig),
                };
                uncached_items.push((sched, expected, f, Some(existing)));
                continue;
            }
        }

        let sched = ScheduledFile {
            path: f.path.clone(),
            dev: f.lstat_dev,
            ino: f.lstat_ino,
            size: f.scan_size,
        };
        let expected = ExpectedFileMeta {
            node_id: f.node_id,
            size: f.scan_size,
            mtime_sec: f.scan_mtime_sec,
            mtime_nsec: f.scan_mtime_nsec,
        };
        uncached_items.push((sched, expected, f, None));
    }

    let scheduler = IoScheduler::new(platform, cancel);
    let mut files_hashed = 0usize;
    let mut bytes_hashed = 0u64;
    let mut last_pool_mode = String::new();

    if !uncached_items.is_empty() {
        let sched_list: Vec<ScheduledFile> = uncached_items
            .iter()
            .map(|(s, _, _, _)| s.clone())
            .collect();
        let total = sched_list.len() as u64;
        let pool_mode = scheduler.classify_pool_mode(&sched_list);
        last_pool_mode = pool_mode.as_str().to_string();

        let by_path: HashMap<PathBuf, (ExpectedFileMeta, FileEntry, Option<ProcessedVideo>)> =
            uncached_items
                .into_iter()
                .map(|(s, m, f, cached_pv)| (s.path, (m, f, cached_pv)))
                .collect();

        on_progress(DedupeProgress {
            stage: "hashing".to_string(),
            files_done: 0,
            files_total: total,
            bytes_hashed: 0,
            pool_mode: last_pool_mode.clone(),
            active: true,
            error: String::new(),
        });

        let single_thread_ffmpeg = pool_mode == crate::io_sched::PoolMode::RotationalLba;
        let done_counter = AtomicUsize::new(0);
        let bytes_counter = AtomicU64::new(0);

        let outcomes = scheduler
            .execute_reads(sched_list, |item, _buf| {
                let (expected, file_entry, existing) = &by_path[&item.path];
                let res = inspect_and_fingerprint_video(
                    ffmpeg_path,
                    caps,
                    params,
                    item,
                    expected,
                    file_entry,
                    existing.as_ref(),
                    single_thread_ffmpeg,
                    cancel,
                );
                if let Ok(Some(_)) = &res {
                    bytes_counter.fetch_add(expected.size, Ordering::Relaxed);
                }
                let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if done == total as usize || done.is_multiple_of(8) {
                    on_progress(DedupeProgress {
                        stage: "hashing".to_string(),
                        files_done: done as u64,
                        files_total: total,
                        bytes_hashed: bytes_counter.load(Ordering::Relaxed),
                        pool_mode: last_pool_mode.clone(),
                        active: true,
                        error: String::new(),
                    });
                }
                res
            })
            .map_err(|Cancelled| {
                emit_cancelled(
                    "hashing",
                    done_counter.load(Ordering::Relaxed) as u64,
                    total,
                    bytes_counter.load(Ordering::Relaxed),
                    &last_pool_mode,
                    &on_progress,
                );
                "video deduplication cancelled".to_string()
            })?;

        drop(by_path);
        bytes_hashed = bytes_counter.load(Ordering::Relaxed);
        let mut pending_db_rows: Vec<MediaSignatureRow> = Vec::new();

        for outcome in outcomes {
            match outcome {
                Ok(Some(pv)) => {
                    files_hashed += 1;
                    if let Some(database) = db {
                        let blob = pv
                            .sig
                            .as_ref()
                            .map(encode_video_signature_blob)
                            .unwrap_or_default();
                        pending_db_rows.push(MediaSignatureRow {
                            path: pv.file.path.to_string_lossy().into_owned(),
                            mtime_ns: combine_mtime_ns(
                                pv.file.scan_mtime_sec,
                                pv.file.scan_mtime_nsec,
                            ),
                            size: pv.file.scan_size,
                            kind: "video".to_string(),
                            hash_type: hash_type_key.to_string(),
                            hash_bits: 64,
                            signature_blob: blob,
                            width: pv.meta.width,
                            height: pv.meta.height,
                            duration_ms: pv.meta.duration_ms,
                            codec: pv.meta.codec.clone(),
                            bitrate: pv.meta.bitrate,
                            exif_fields: if pv.meta.has_audio { 1 } else { 0 },
                            exif_timestamp: None,
                            corrupt: pv.meta.corrupt,
                            corrupt_reason: pv.meta.corrupt_reason.clone(),
                        });
                        if pending_db_rows.len() >= DB_BATCH_SIZE {
                            let _ = database.put_cached_media_signatures(&pending_db_rows);
                            pending_db_rows.clear();
                        }
                    }
                    processed.push(pv);
                }
                Ok(None) => {}
                Err(ReadFailure::Cancelled) => {
                    emit_cancelled(
                        "hashing",
                        done_counter.load(Ordering::Relaxed) as u64,
                        total,
                        bytes_hashed,
                        &last_pool_mode,
                        &on_progress,
                    );
                    return Err("video deduplication cancelled".to_string());
                }
                Err(ReadFailure::Mutated | ReadFailure::IoError) => {}
            }
        }

        if !pending_db_rows.is_empty()
            && let Some(database) = db
        {
            let _ = database.put_cached_media_signatures(&pending_db_rows);
        }
    }

    if check_cancelled(
        cancel,
        "matching",
        files_hashed as u64,
        files_hashed as u64,
        bytes_hashed,
        &last_pool_mode,
        &on_progress,
    ) {
        return Err("video deduplication cancelled".to_string());
    }

    on_progress(DedupeProgress {
        stage: "matching".to_string(),
        files_done: files_hashed as u64,
        files_total: files_hashed as u64,
        bytes_hashed,
        pool_mode: last_pool_mode.clone(),
        active: true,
        error: String::new(),
    });

    for pv in &processed {
        if pv.meta.corrupt && pv.sig.is_none() {
            let reason = pv
                .meta
                .corrupt_reason
                .as_deref()
                .unwrap_or("unreadable corrupt video");
            report
                .warnings
                .push(format!("{}: {reason}", pv.file.path.display()));
        }
    }

    let hashable_indices: Vec<usize> = processed
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.sig.as_ref().map(|_| i))
        .collect();

    let mut uf = UnionFind::new(processed.len());
    let mut pair_sims: HashMap<(usize, usize), f32> = HashMap::new();
    // Maps short_idx -> (parent_long_idx, offset_secs_in_parent, sim_pct) so transitive
    // multi-hop sub-clip chains resolve their cumulative offset relative to the keeper.
    let mut clip_edges: HashMap<usize, (usize, f64, f32)> = HashMap::new();

    // Stage 1: Full-video perceptual 3D-DCT + BK-Tree + duration tolerance + temporal frame verification.
    let dur_tol_pct = params.effective_duration_tolerance_pct();
    let max_hamming: u32 = 8; // >= 87.5% 3D-DCT bit agreement
    let mut bk_tree = BkTree::new();
    for (step, &idx) in hashable_indices.iter().enumerate() {
        if step.is_multiple_of(128)
            && check_cancelled(
                cancel,
                "matching",
                files_hashed as u64,
                files_hashed as u64,
                bytes_hashed,
                &last_pool_mode,
                &on_progress,
            )
        {
            return Err("video deduplication cancelled".to_string());
        }
        if let Some(ref sig) = processed[idx].sig {
            let hits = bk_tree.query(&sig.dct_hash, max_hamming);
            for (other_idx, dist) in hits {
                let a = &processed[idx];
                let b = &processed[other_idx];
                if !durations_within_tolerance(a.meta.duration_ms, b.meta.duration_ms, dur_tol_pct)
                {
                    continue;
                }
                let Some(ref sig_other) = b.sig else {
                    continue;
                };
                let dct_sim = (1.0 - (dist as f32 / 64.0)) * 100.0;
                let (ahash_sim, temporal_ssim) = temporal_frame_similarity(
                    &sig.slice_hashes,
                    &sig.slice_thumbs,
                    &sig_other.slice_hashes,
                    &sig_other.slice_thumbs,
                );
                if ahash_sim >= 78.0 && temporal_ssim >= 0.55 {
                    let combined =
                        (0.50 * dct_sim + 0.30 * ahash_sim + 0.20 * (temporal_ssim * 100.0))
                            .clamp(0.0, 100.0);
                    pair_sims.insert(ordered_pair(idx, other_idx), combined);
                    uf.union(idx, other_idx);
                }
            }
            bk_tree.insert(idx, sig.dct_hash);
        }
    }

    // Stage 2: Partial sub-clip audio chroma alignment (when enabled).
    if params.enable_partial_clips {
        let min_ratio = params.effective_min_clip_ratio_pct();
        let min_audio_sim = params.effective_audio_sim_pct();

        let mut by_dur: Vec<usize> = hashable_indices
            .iter()
            .copied()
            .filter(|&idx| {
                processed[idx].meta.duration_ms.unwrap_or(0) > 0
                    && processed[idx]
                        .sig
                        .as_ref()
                        .is_some_and(|s| !s.chroma.is_empty())
            })
            .collect();
        by_dur.sort_by_key(|&idx| processed[idx].meta.duration_ms.unwrap_or(0));

        for pos_s in 0..by_dur.len() {
            if check_cancelled(
                cancel,
                "matching",
                files_hashed as u64,
                files_hashed as u64,
                bytes_hashed,
                &last_pool_mode,
                &on_progress,
            ) {
                return Err("video deduplication cancelled".to_string());
            }
            let short_idx = by_dur[pos_s];
            let short_dur = processed[short_idx].meta.duration_ms.unwrap_or(0);
            let Some(ref short_sig) = processed[short_idx].sig else {
                continue;
            };
            let mut best_match: Option<(usize, f32, f32)> = None;

            for &long_idx in by_dur.iter().skip(pos_s + 1).rev() {
                if cancel.load(Ordering::Acquire) {
                    emit_cancelled(
                        "matching",
                        files_hashed as u64,
                        files_hashed as u64,
                        bytes_hashed,
                        &last_pool_mode,
                        &on_progress,
                    );
                    return Err("video deduplication cancelled".to_string());
                }
                if uf.find(short_idx) == uf.find(long_idx) {
                    continue;
                }
                let long_dur = processed[long_idx].meta.duration_ms.unwrap_or(0);
                if long_dur <= short_dur || long_dur == 0 {
                    continue;
                }
                let ratio_pct = (short_dur as f64 / long_dur as f64) * 100.0;
                if ratio_pct < f64::from(min_ratio) {
                    continue;
                }
                let Some(ref long_sig) = processed[long_idx].sig else {
                    continue;
                };
                if let Some((offset_secs, sim_pct)) = align_chroma_subclip(
                    &short_sig.chroma,
                    &long_sig.chroma,
                    CHROMA_HOP_SECS,
                    min_audio_sim,
                ) && best_match.is_none_or(|(_, _, prev_sim)| sim_pct > prev_sim)
                {
                    best_match = Some((long_idx, offset_secs, sim_pct));
                }
            }

            if let Some((long_idx, offset_secs, sim_pct)) = best_match {
                pair_sims.insert(ordered_pair(short_idx, long_idx), sim_pct);
                clip_edges.insert(short_idx, (long_idx, f64::from(offset_secs), sim_pct));
                uf.union(short_idx, long_idx);
            }
        }
    }

    // Resolve cumulative transitive sub-clip offsets along parent chains (acyclic because parent duration > child duration).
    let mut clip_offsets: HashMap<usize, (f64, f32)> = HashMap::with_capacity(clip_edges.len());
    for (&short_idx, &(_, _, sim_pct)) in &clip_edges {
        let mut total_offset = 0.0f64;
        let mut cur = short_idx;
        let mut hops = 0usize;
        while let Some(&(parent, off, _)) = clip_edges.get(&cur) {
            total_offset += off;
            cur = parent;
            hops += 1;
            if hops > 32 {
                break;
            }
        }
        clip_offsets.insert(short_idx, (total_offset, sim_pct));
    }

    let mut components: HashMap<usize, Vec<usize>> = HashMap::new();
    for &idx in &hashable_indices {
        components.entry(uf.find(idx)).or_default().push(idx);
    }
    components.retain(|_, members| members.len() >= 2);

    let mut extent_cache: HashMap<PathBuf, ExtentSummary> = HashMap::new();
    let mut used_group_ids: std::collections::HashSet<String> =
        std::collections::HashSet::with_capacity(components.len());
    let mut groups: Vec<DuplicateGroup> = Vec::with_capacity(components.len());

    for (_, mut members) in components {
        members.sort_unstable();
        let mut group_edge_sims = Vec::new();
        for a_pos in 0..members.len() {
            for b_pos in (a_pos + 1)..members.len() {
                if let Some(&sim) = pair_sims.get(&ordered_pair(members[a_pos], members[b_pos])) {
                    group_edge_sims.push(sim);
                }
            }
        }
        let group_sim = if group_edge_sims.is_empty() {
            100.0
        } else {
            group_edge_sims.iter().sum::<f32>() / group_edge_sims.len() as f32
        };

        let mut group_clip_offset: Option<f64> = None;
        let items: Vec<DuplicateItem> = members
            .iter()
            .map(|&idx| {
                let p = &processed[idx];
                let allocated = inode_allocated
                    .get(&(p.file.lstat_dev, p.file.lstat_ino))
                    .copied()
                    .unwrap_or(p.file.allocated);
                let ext_summary = inspect_cached_extent(
                    platform,
                    &mut extent_cache,
                    &p.file.path,
                    p.file.scan_size,
                );
                let (clip_offset_secs, item_sim) = match clip_offsets.get(&idx) {
                    Some(&(off, sim)) => {
                        if group_clip_offset.is_none() {
                            group_clip_offset = Some(off);
                        }
                        (Some(off), sim)
                    }
                    None => (None, group_sim),
                };
                DuplicateItem {
                    path: p.file.path.to_string_lossy().into_owned(),
                    name: p.file.name.clone(),
                    size: p.file.scan_size,
                    allocated,
                    mtime: p.file.scan_mtime_sec,
                    dev: p.file.lstat_dev,
                    ino: p.file.lstat_ino,
                    shared_extents: ext_summary.shared_bytes > 0,
                    in_recycle: p.file.in_recycle,
                    is_keeper: false,
                    locked_keeper: false,
                    similarity_pct: Some(item_sim),
                    width: p.meta.width,
                    height: p.meta.height,
                    duration_ms: p.meta.duration_ms,
                    duration_secs: p.meta.duration_ms.map(|ms| ms as f64 / 1000.0),
                    bitrate: p.meta.bitrate,
                    bitrate_kbps: p.meta.bitrate,
                    codec: p.meta.codec.clone(),
                    corrupt: p.meta.corrupt,
                    defect_reason: p.meta.corrupt_reason.clone(),
                    clip_offset_secs,
                    physical_non_shared: Some(
                        ext_summary.physical_non_shared.min(p.file.scan_size),
                    ),
                    ..Default::default()
                }
            })
            .collect();

        let sig_hex = processed[members[0]]
            .sig
            .as_ref()
            .map(|s| s.dct_hash.to_hex())
            .unwrap_or_else(|| "0000000000000000".to_string());

        let base_id = format!("video:{sig_hex}");
        let group_id = if used_group_ids.insert(base_id.clone()) {
            base_id
        } else {
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{base_id}-{suffix}");
                if used_group_ids.insert(candidate.clone()) {
                    break candidate;
                }
                suffix += 1;
            }
        };

        groups.push(DuplicateGroup {
            id: group_id,
            kind: DedupeGroupKind::Video,
            hash: sig_hex,
            size: 0,
            reclaimable_bytes: 0,
            physical_reclaimable_bytes: 0,
            already_reflinked: false,
            items,
            mode: DedupeMode::Video,
            similarity_pct: Some(group_sim),
            clip_offset_secs: group_clip_offset,
        });
    }

    report.groups = groups;
    apply_keep_policy(&mut report, &KeepPolicy::default());

    for group in &mut report.groups {
        let keeper_size = group.items.first().map(|i| i.size).unwrap_or(0);
        group.size = keeper_size;
        group.reclaimable_bytes = group.items.iter().skip(1).map(|i| i.size).sum();
        group.physical_reclaimable_bytes = group
            .items
            .iter()
            .skip(1)
            .map(|item| {
                let ext = inspect_cached_extent(
                    platform,
                    &mut extent_cache,
                    Path::new(&item.path),
                    item.size,
                );
                ext.physical_non_shared.min(item.size)
            })
            .sum();
        if let Some(keeper) = group.items.first_mut() {
            keeper.similarity_pct = Some(100.0);
            keeper.clip_offset_secs = None;
        }
    }

    report.groups.sort_by(|a, b| {
        b.reclaimable_bytes
            .cmp(&a.reclaimable_bytes)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.hash.cmp(&b.hash))
    });

    report.groups_count = report.groups.len();
    report.file_groups_count = report.groups.len();
    report.duplicate_files_count = report
        .groups
        .iter()
        .map(|g| g.items.len().saturating_sub(1))
        .sum();
    report.reclaimable_bytes = report.groups.iter().map(|g| g.reclaimable_bytes).sum();
    report.physical_reclaimable_bytes = report
        .groups
        .iter()
        .map(|g| g.physical_reclaimable_bytes)
        .sum();
    report.files_hashed = files_hashed;
    report.duration_secs = started.elapsed().as_secs_f64();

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
fn inspect_and_fingerprint_video(
    ffmpeg_path: &Path,
    caps: &MediaCapabilities,
    params: &VideoDedupeParams,
    item: &ScheduledFile,
    expected: &ExpectedFileMeta,
    file_entry: &FileEntry,
    existing: Option<&ProcessedVideo>,
    single_thread_ffmpeg: bool,
    cancel: &AtomicBool,
) -> Result<Option<ProcessedVideo>, ReadFailure> {
    if cancel.load(Ordering::Acquire) {
        return Err(ReadFailure::Cancelled);
    }

    // Verify file metadata still matches scan before invoking ffmpeg.
    let meta_now = fs::symlink_metadata(&item.path).map_err(|_| ReadFailure::IoError)?;
    let (mtime_sec, mtime_nsec) = crate::dedupe::meta_mtime(&meta_now);
    if !meta_now.is_file()
        || meta_now.len() != expected.size
        || mtime_sec != expected.mtime_sec
        || mtime_nsec != expected.mtime_nsec
    {
        return Err(ReadFailure::Mutated);
    }

    let file_uri = canonical_file_uri(&item.path);

    if let Some(prev) = existing {
        let mut sig = prev
            .sig
            .clone()
            .expect("existing video must have signature");
        if params.enable_partial_clips && prev.meta.has_audio && !sig.has_chroma {
            match extract_audio_chroma(ffmpeg_path, &file_uri, cancel) {
                Ok(chroma) => {
                    sig.chroma = chroma;
                    sig.has_chroma = true;
                }
                Err(SubprocessError::Cancelled) => return Err(ReadFailure::Cancelled),
                Err(_) => {
                    sig.has_chroma = true;
                }
            }
        }
        return Ok(Some(ProcessedVideo {
            file: file_entry.clone(),
            meta: prev.meta.clone(),
            sig: Some(sig),
        }));
    }

    // Decode keyframes AND capture ffmpeg's stream metadata header from stderr in a SINGLE
    // process spawn (~2x faster than spawning a separate `ffmpeg -i` probe first).
    let (frames, decode_stderr) = match decode_video_keyframes(
        ffmpeg_path,
        &file_uri,
        params.hwaccel,
        caps,
        single_thread_ffmpeg,
        cancel,
    ) {
        Ok(res) => res,
        Err(SubprocessError::Cancelled) => return Err(ReadFailure::Cancelled),
        Err(SubprocessError::TimedOut) => {
            let m = VideoMetadata {
                corrupt: true,
                corrupt_reason: Some("ffmpeg keyframe decode timed out".to_string()),
                ..Default::default()
            };
            return Ok(Some(ProcessedVideo {
                file: file_entry.clone(),
                meta: m,
                sig: None,
            }));
        }
        Err(SubprocessError::SpawnFailed) => return Err(ReadFailure::IoError),
    };

    let mut meta = parse_ffmpeg_metadata(&decode_stderr);
    // Real ffmpeg emits full Input/Duration/Stream headers on stderr during keyframe decode.
    // If a quiet wrapper or custom shim omitted stderr metadata, fall back to a fast probe.
    if meta.duration_ms.is_none() && meta.width.is_none() && !meta.has_audio {
        let probe_args = [
            OsStr::new("-hide_banner"),
            OsStr::new("-nostdin"),
            OsStr::new("-protocol_whitelist"),
            OsStr::new("file"),
            OsStr::new("-i"),
            file_uri.as_os_str(),
        ];
        if let Ok(probe_out) = run_ffmpeg_bounded(
            ffmpeg_path,
            &probe_args,
            64 * 1024,
            MAX_STDERR_BYTES,
            Duration::from_secs(10),
            cancel,
        ) {
            let probe_stderr = String::from_utf8_lossy(&probe_out.stderr);
            let probed = parse_ffmpeg_metadata(&probe_stderr);
            if probed.has_video || probed.duration_ms.is_some() || probed.has_audio {
                meta = probed;
            }
        }
    }
    if !meta.has_video && !frames.is_empty() {
        meta.has_video = true;
    }
    if !meta.has_video {
        if !meta.corrupt {
            meta.corrupt = true;
            meta.corrupt_reason = Some("no video stream detected".to_string());
        }
        return Ok(Some(ProcessedVideo {
            file: file_entry.clone(),
            meta,
            sig: None,
        }));
    }

    if frames.is_empty() {
        meta.corrupt = true;
        if meta.corrupt_reason.is_none() {
            meta.corrupt_reason = Some("failed to decode any video keyframes".to_string());
        }
        return Ok(Some(ProcessedVideo {
            file: file_entry.clone(),
            meta,
            sig: None,
        }));
    }

    let trimmed = trim_end_frames(&frames, meta.duration_ms, params.cut_ends);
    let dct_hash = compute_3d_dct_hash(trimmed);
    let (slice_hashes, slice_thumbs) = compute_temporal_slice_data(trimmed);

    let (chroma, has_chroma) = if params.enable_partial_clips && meta.has_audio {
        match extract_audio_chroma(ffmpeg_path, &file_uri, cancel) {
            Ok(c) => (c, true),
            Err(SubprocessError::Cancelled) => return Err(ReadFailure::Cancelled),
            Err(_) => (Vec::new(), true),
        }
    } else {
        (Vec::new(), false)
    };

    Ok(Some(ProcessedVideo {
        file: file_entry.clone(),
        meta,
        sig: Some(VideoSignature {
            dct_hash,
            slice_hashes,
            slice_thumbs,
            chroma,
            has_chroma,
        }),
    }))
}

fn decode_video_keyframes(
    ffmpeg_path: &Path,
    file_uri: &OsStr,
    hwaccel_mode: HwAccelMode,
    caps: &MediaCapabilities,
    single_thread: bool,
    cancel: &AtomicBool,
) -> Result<(Vec<[u8; KEYFRAME_BYTES]>, String), SubprocessError> {
    let selected_hwaccel = select_hwaccel(hwaccel_mode, caps);
    if let Some(hw) = selected_hwaccel {
        let mut args: Vec<OsString> = vec![
            OsString::from("-hide_banner"),
            OsString::from("-nostdin"),
            OsString::from("-protocol_whitelist"),
            OsString::from("file"),
            OsString::from("-hwaccel"),
            OsString::from(hw),
        ];
        if single_thread {
            args.push(OsString::from("-threads"));
            args.push(OsString::from("1"));
        }
        if hw == "vaapi" {
            args.push(OsString::from("-hwaccel_device"));
            args.push(OsString::from("/dev/dri/renderD128"));
        }
        args.extend([
            OsString::from("-skip_frame"),
            OsString::from("nokey"),
            OsString::from("-i"),
            file_uri.to_os_string(),
            OsString::from("-an"),
            OsString::from("-sn"),
            OsString::from("-dn"),
            OsString::from("-vf"),
            OsString::from(format!("scale={KEYFRAME_SIDE}:{KEYFRAME_SIDE}")),
            OsString::from("-frames:v"),
            OsString::from(MAX_KEYFRAMES.to_string()),
            OsString::from("-f"),
            OsString::from("rawvideo"),
            OsString::from("-pix_fmt"),
            OsString::from("gray"),
            OsString::from("-"),
        ]);
        let arg_refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
        if let Ok(out) = run_ffmpeg_bounded(
            ffmpeg_path,
            &arg_refs,
            MAX_RAWVIDEO_BYTES,
            MAX_STDERR_BYTES,
            FFMPEG_DECODE_TIMEOUT,
            cancel,
        ) && out.status.success()
        {
            let frames = split_rawvideo_frames(&out.stdout);
            if !frames.is_empty() {
                return Ok((frames, String::from_utf8_lossy(&out.stderr).into_owned()));
            }
        }
    }

    // Pure software decode fallback (or default when hwaccel is None/unavailable).
    let max_frames_str = MAX_KEYFRAMES.to_string();
    let scale_str = format!("scale={KEYFRAME_SIDE}:{KEYFRAME_SIDE}");
    let mut args: Vec<&OsStr> = vec![
        OsStr::new("-hide_banner"),
        OsStr::new("-nostdin"),
        OsStr::new("-protocol_whitelist"),
        OsStr::new("file"),
    ];
    if single_thread {
        args.push(OsStr::new("-threads"));
        args.push(OsStr::new("1"));
    }
    args.extend_from_slice(&[
        OsStr::new("-skip_frame"),
        OsStr::new("nokey"),
        OsStr::new("-i"),
        file_uri,
        OsStr::new("-an"),
        OsStr::new("-sn"),
        OsStr::new("-dn"),
        OsStr::new("-vf"),
        OsStr::new(&scale_str),
        OsStr::new("-frames:v"),
        OsStr::new(&max_frames_str),
        OsStr::new("-f"),
        OsStr::new("rawvideo"),
        OsStr::new("-pix_fmt"),
        OsStr::new("gray"),
        OsStr::new("-"),
    ]);
    let out = run_ffmpeg_bounded(
        ffmpeg_path,
        &args,
        MAX_RAWVIDEO_BYTES,
        MAX_STDERR_BYTES,
        FFMPEG_DECODE_TIMEOUT,
        cancel,
    )?;
    Ok((
        split_rawvideo_frames(&out.stdout),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn select_hwaccel(mode: HwAccelMode, caps: &MediaCapabilities) -> Option<&'static str> {
    match mode {
        HwAccelMode::None => None,
        HwAccelMode::Vaapi => caps.vaapi.then_some("vaapi"),
        HwAccelMode::Qsv => caps.qsv.then_some("qsv"),
        HwAccelMode::Auto => {
            if caps.vaapi {
                Some("vaapi")
            } else if caps.qsv {
                Some("qsv")
            } else {
                None
            }
        }
    }
}

fn split_rawvideo_frames(bytes: &[u8]) -> Vec<[u8; KEYFRAME_BYTES]> {
    let (chunks, _) = bytes.as_chunks::<KEYFRAME_BYTES>();
    chunks.iter().take(MAX_KEYFRAMES).copied().collect()
}

fn extract_audio_chroma(
    ffmpeg_path: &Path,
    file_uri: &OsStr,
    cancel: &AtomicBool,
) -> Result<Vec<[f32; 12]>, SubprocessError> {
    let rate_str = AUDIO_SAMPLE_RATE.to_string();
    let max_dur_str = MAX_AUDIO_DECODE_SECS.to_string();
    let args = [
        OsStr::new("-hide_banner"),
        OsStr::new("-nostdin"),
        OsStr::new("-protocol_whitelist"),
        OsStr::new("file"),
        OsStr::new("-i"),
        file_uri,
        OsStr::new("-vn"),
        OsStr::new("-sn"),
        OsStr::new("-dn"),
        OsStr::new("-t"),
        OsStr::new(&max_dur_str),
        OsStr::new("-ac"),
        OsStr::new("1"),
        OsStr::new("-ar"),
        OsStr::new(&rate_str),
        OsStr::new("-f"),
        OsStr::new("s16le"),
        OsStr::new("-"),
    ];
    let (_status, frames, _stderr) = run_ffmpeg_streaming_stdout(
        ffmpeg_path,
        &args,
        MAX_STDERR_BYTES,
        FFMPEG_DECODE_TIMEOUT,
        cancel,
        |r| {
            compute_chroma_frames_from_reader(
                r,
                AUDIO_SAMPLE_RATE,
                CHROMA_HOP_SECS,
                MAX_PCM_BYTES,
                cancel,
            )
        },
    )?;
    Ok(frames)
}

fn canonical_file_uri(path: &Path) -> OsString {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            lexical_clean(path)
        } else if let Ok(cwd) = std::env::current_dir() {
            lexical_clean(&cwd.join(path))
        } else {
            lexical_clean(path)
        }
    });
    let mut uri = OsString::from("file:");
    uri.push(abs.as_os_str());
    uri
}

fn run_ffmpeg_bounded(
    ffmpeg_path: &Path,
    args: &[&OsStr],
    max_stdout: usize,
    max_stderr: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<BoundedOutput, SubprocessError> {
    let (status, stdout, stderr) =
        run_ffmpeg_streaming_stdout(ffmpeg_path, args, max_stderr, timeout, cancel, |r| {
            read_capped(r, max_stdout)
        })?;
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
    })
}

fn run_ffmpeg_streaming_stdout<T, F>(
    ffmpeg_path: &Path,
    args: &[&OsStr],
    max_stderr: usize,
    timeout: Duration,
    cancel: &AtomicBool,
    stdout_fn: F,
) -> Result<(ExitStatus, T, Vec<u8>), SubprocessError>
where
    T: Default + Send,
    F: FnOnce(std::process::ChildStdout) -> T + Send,
{
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|_| SubprocessError::SpawnFailed)?;

    let mut child_stdout = child.stdout.take();
    let mut child_stderr = child.stderr.take();
    let deadline = Instant::now() + timeout;

    std::thread::scope(|scope| {
        let out_handle =
            scope.spawn(move || child_stdout.take().map(stdout_fn).unwrap_or_default());
        let err_handle = scope.spawn(move || {
            child_stderr
                .take()
                .map(|r| read_capped(r, max_stderr))
                .unwrap_or_default()
        });

        let status = loop {
            if cancel.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                drop(out_handle.join());
                drop(err_handle.join());
                return Err(SubprocessError::Cancelled);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                drop(out_handle.join());
                drop(err_handle.join());
                return Err(SubprocessError::TimedOut);
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(Duration::from_millis(15)),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(out_handle.join());
                    drop(err_handle.join());
                    return Err(SubprocessError::SpawnFailed);
                }
            }
        };

        let stdout_val = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();
        Ok((status, stdout_val, stderr))
    })
}

fn read_capped<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            // Drain excess bytes to EOF so the child process does not receive SIGPIPE.
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            break;
        }
        let to_read = remaining.min(chunk.len());
        match reader.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buf
}

/// Parses `ffmpeg -hide_banner -nostdin -protocol_whitelist file -i <path>` stderr output.
pub fn parse_ffmpeg_metadata(stderr: &str) -> VideoMetadata {
    let mut meta = VideoMetadata::default();
    let mut error_hint: Option<String> = None;

    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some(after_dur) = line.strip_prefix("Duration:") {
            let first_field = after_dur.split(',').next().unwrap_or("").trim();
            if !first_field.eq_ignore_ascii_case("N/A") {
                meta.duration_ms = parse_duration_ms(first_field);
            }
            if let Some(br) = parse_bitrate_kbps(after_dur) {
                meta.bitrate = Some(br);
            }
            continue;
        }

        if line.starts_with("Stream #") {
            if let Some(idx) = line.find("Video:") {
                meta.has_video = true;
                let rest = &line[idx + "Video:".len()..];
                if meta.codec.is_none() {
                    meta.codec = parse_stream_codec(rest);
                }
                if (meta.width.is_none() || meta.height.is_none())
                    && let Some((w, h)) = parse_stream_resolution(rest)
                {
                    meta.width = Some(w);
                    meta.height = Some(h);
                }
                if meta.bitrate.is_none() {
                    meta.bitrate = parse_bitrate_kbps(rest);
                }
            } else if line.contains("Audio:") {
                meta.has_audio = true;
            }
            continue;
        }

        let lower = line.to_ascii_lowercase();
        if error_hint.is_none()
            && (lower.contains("invalid data found")
                || lower.contains("moov atom not found")
                || lower.contains("error reading header")
                || lower.contains("truncated"))
        {
            error_hint = Some(line.to_string());
        }
    }

    if error_hint.is_some() && (!meta.has_video || meta.duration_ms.is_none()) {
        meta.corrupt = true;
        meta.corrupt_reason = error_hint;
    }

    meta
}

fn parse_duration_ms(raw: &str) -> Option<u64> {
    let mut parts = raw.trim().split(':');
    let hours: u64 = parts.next()?.parse().ok()?;
    let mins: u64 = parts.next()?.parse().ok()?;
    let secs_part = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let (secs_whole_str, frac_ms) = match secs_part.split_once('.') {
        Some((w, frac)) => {
            let mut ms_digits = String::with_capacity(3);
            for ch in frac.chars().take(3) {
                if !ch.is_ascii_digit() {
                    return None;
                }
                ms_digits.push(ch);
            }
            while ms_digits.len() < 3 {
                ms_digits.push('0');
            }
            let ms: u64 = if ms_digits.is_empty() {
                0
            } else {
                ms_digits.parse().ok()?
            };
            (w, ms)
        }
        None => (secs_part, 0),
    };

    let secs_whole: u64 = secs_whole_str.parse().ok()?;
    let total_secs = hours
        .saturating_mul(3600)
        .saturating_add(mins.saturating_mul(60))
        .saturating_add(secs_whole);
    Some(total_secs.saturating_mul(1000).saturating_add(frac_ms))
}

fn parse_bitrate_kbps(text: &str) -> Option<u32> {
    let idx = text.find("kb/s")?;
    let before = text[..idx].trim_end();
    let token = before.split_whitespace().last()?;
    token.parse::<u32>().ok()
}

fn parse_stream_codec(rest: &str) -> Option<String> {
    let first_part = rest.trim().split(',').next()?.trim();
    let token = first_part
        .split(|c: char| c.is_whitespace() || c == '(')
        .next()?
        .trim();
    if token.is_empty() || token.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(token.to_ascii_lowercase())
    }
}

fn parse_stream_resolution(rest: &str) -> Option<(u32, u32)> {
    for segment in rest.split(',') {
        for word in segment.split_whitespace() {
            let clean = word.trim_matches(|c: char| c == '[' || c == ']' || c == '(' || c == ')');
            if let Some((w_str, h_str)) = clean.split_once('x')
                && !w_str.is_empty()
                && !h_str.is_empty()
                && w_str.bytes().all(|b| b.is_ascii_digit())
                && h_str.bytes().all(|b| b.is_ascii_digit())
                && !w_str.starts_with('0')
                && !h_str.starts_with('0')
                && let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>())
                && (16..=65_536).contains(&w)
                && (16..=65_536).contains(&h)
            {
                return Some((w, h));
            }
        }
    }
    None
}

/// Drops the first 5% and last 5% of sampled keyframes when `cut_ends` is enabled and `duration_ms >= 30_000`.
pub fn trim_end_frames(
    frames: &[[u8; KEYFRAME_BYTES]],
    duration_ms: Option<u64>,
    cut_ends: bool,
) -> &[[u8; KEYFRAME_BYTES]] {
    if !cut_ends || duration_ms.unwrap_or(0) < 30_000 || frames.len() < 4 {
        return frames;
    }
    let trim = ((frames.len() as f64) * 0.05).round().max(1.0) as usize;
    if trim * 2 >= frames.len() {
        return frames;
    }
    &frames[trim..frames.len() - trim]
}

fn resample_to_8x8x8(
    frames: &[[u8; KEYFRAME_BYTES]],
) -> [[[f64; SLICE_SIDE]; SLICE_SIDE]; TEMPORAL_SLICES] {
    let mut cube = [[[0.0f64; SLICE_SIDE]; SLICE_SIDE]; TEMPORAL_SLICES];
    if frames.is_empty() {
        return cube;
    }

    let downsampled: Vec<[[f64; SLICE_SIDE]; SLICE_SIDE]> = frames
        .iter()
        .map(|f| {
            let mut out = [[0.0f64; SLICE_SIDE]; SLICE_SIDE];
            for (y8, row) in out.iter_mut().enumerate() {
                for (x8, slot) in row.iter_mut().enumerate() {
                    let y0 = y8 * 2;
                    let x0 = x8 * 2;
                    let sum = f64::from(f[y0 * KEYFRAME_SIDE + x0])
                        + f64::from(f[y0 * KEYFRAME_SIDE + x0 + 1])
                        + f64::from(f[(y0 + 1) * KEYFRAME_SIDE + x0])
                        + f64::from(f[(y0 + 1) * KEYFRAME_SIDE + x0 + 1]);
                    *slot = sum * 0.25;
                }
            }
            out
        })
        .collect();

    let n = downsampled.len();
    if n == 1 {
        for slice in &mut cube {
            *slice = downsampled[0];
        }
        return cube;
    }

    if n <= TEMPORAL_SLICES {
        for (t, slice) in cube.iter_mut().enumerate() {
            let pos = (t as f64) * ((n - 1) as f64) / ((TEMPORAL_SLICES - 1) as f64);
            let lo = pos.floor() as usize;
            let hi = (lo + 1).min(n - 1);
            let frac = pos - lo as f64;
            for y in 0..SLICE_SIDE {
                for x in 0..SLICE_SIDE {
                    slice[y][x] =
                        downsampled[lo][y][x] * (1.0 - frac) + downsampled[hi][y][x] * frac;
                }
            }
        }
    } else {
        for (t, slice) in cube.iter_mut().enumerate() {
            let start = t * n / TEMPORAL_SLICES;
            let end = ((t + 1) * n / TEMPORAL_SLICES).max(start + 1);
            let count = (end - start) as f64;
            for frame in &downsampled[start..end] {
                for y in 0..SLICE_SIDE {
                    for x in 0..SLICE_SIDE {
                        slice[y][x] += frame[y][x];
                    }
                }
            }
            for row in slice.iter_mut() {
                for px in row.iter_mut() {
                    *px /= count;
                }
            }
        }
    }

    cube
}

fn dct1d_8(x: &[f64; 8]) -> [f64; 8] {
    let mut out = [0.0f64; 8];
    for (k, slot) in out.iter_mut().enumerate() {
        let alpha = if k == 0 {
            (1.0 / 8.0_f64).sqrt()
        } else {
            (2.0 / 8.0_f64).sqrt()
        };
        let mut sum = 0.0f64;
        for (n, &val) in x.iter().enumerate() {
            let angle = std::f64::consts::PI * (k as f64) * (2.0 * (n as f64) + 1.0) / 16.0;
            sum += val * angle.cos();
        }
        *slot = alpha * sum;
    }
    out
}

/// Computes a 64-bit 3D-DCT temporal perceptual hash over an `8x8x8` resampled video cube.
pub fn compute_3d_dct_hash(frames: &[[u8; KEYFRAME_BYTES]]) -> BitHash {
    let mut hash = BitHash::new(64);
    if frames.is_empty() {
        return hash;
    }

    let mut cube = resample_to_8x8x8(frames);

    // 1D DCT along x.
    for slice in &mut cube {
        for row in slice.iter_mut() {
            *row = dct1d_8(row);
        }
    }

    // 1D DCT along y.
    for slice in &mut cube {
        for x in 0..SLICE_SIDE {
            let mut col = [0.0f64; SLICE_SIDE];
            for y in 0..SLICE_SIDE {
                col[y] = slice[y][x];
            }
            let transformed = dct1d_8(&col);
            for y in 0..SLICE_SIDE {
                slice[y][x] = transformed[y];
            }
        }
    }

    // 1D DCT along t (only low-frequency 4x4x4 octant needed, but 8x8x8 is tiny).
    let mut low = [0.0f64; 64];
    for ky in 0..4 {
        for kx in 0..4 {
            let mut line = [0.0f64; TEMPORAL_SLICES];
            for t in 0..TEMPORAL_SLICES {
                line[t] = cube[t][ky][kx];
            }
            let transformed = dct1d_8(&line);
            for kt in 0..4 {
                low[kt * 16 + ky * 4 + kx] = transformed[kt];
            }
        }
    }

    // Exclude DC (0, 0, 0) so global brightness shifts do not skew the hash.
    let mut ac: Vec<f64> = low.iter().skip(1).copied().collect();
    let med = median_f64(&mut ac);
    for (idx, &val) in low.iter().enumerate().skip(1) {
        if val > med {
            hash.set_bit(idx);
        }
    }
    hash
}

/// Computes per-slice 64-bit average hashes and `8x8` grayscale slice thumbnails.
pub fn compute_temporal_slice_data(
    frames: &[[u8; KEYFRAME_BYTES]],
) -> ([u64; TEMPORAL_SLICES], [[u8; SLICE_BYTES]; TEMPORAL_SLICES]) {
    let cube = resample_to_8x8x8(frames);
    let mut hashes = [0u64; TEMPORAL_SLICES];
    let mut thumbs = [[0u8; SLICE_BYTES]; TEMPORAL_SLICES];

    for t in 0..TEMPORAL_SLICES {
        let mut sum = 0.0f64;
        for y in 0..SLICE_SIDE {
            for x in 0..SLICE_SIDE {
                let v = cube[t][y][x];
                sum += v;
                thumbs[t][y * SLICE_SIDE + x] = v.round().clamp(0.0, 255.0) as u8;
            }
        }
        let mean = sum / (SLICE_BYTES as f64);
        let mut h = 0u64;
        for (bit_idx, &px) in thumbs[t].iter().enumerate() {
            if f64::from(px) > mean {
                h |= 1u64 << bit_idx;
            }
        }
        hashes[t] = h;
    }

    (hashes, thumbs)
}

/// Secondary temporal verification: returns `(per_frame_ahash_sim_pct, temporal_slice_ssim)`.
pub fn temporal_frame_similarity(
    a_hashes: &[u64; TEMPORAL_SLICES],
    a_slices: &[[u8; SLICE_BYTES]; TEMPORAL_SLICES],
    b_hashes: &[u64; TEMPORAL_SLICES],
    b_slices: &[[u8; SLICE_BYTES]; TEMPORAL_SLICES],
) -> (f32, f32) {
    let mut dist_sum = 0u32;
    let mut ssim_sum = 0.0f64;
    for t in 0..TEMPORAL_SLICES {
        dist_sum += (a_hashes[t] ^ b_hashes[t]).count_ones();
        ssim_sum += slice_ssim_8x8(&a_slices[t], &b_slices[t]);
    }
    let mean_dist = dist_sum as f32 / TEMPORAL_SLICES as f32;
    let ahash_sim_pct = ((1.0 - mean_dist / 64.0) * 100.0).clamp(0.0, 100.0);
    let mean_ssim = (ssim_sum / TEMPORAL_SLICES as f64).clamp(0.0, 1.0) as f32;
    (ahash_sim_pct, mean_ssim)
}

fn slice_ssim_8x8(a: &[u8; SLICE_BYTES], b: &[u8; SLICE_BYTES]) -> f64 {
    const C1: f64 = 6.5025;
    const C2: f64 = 58.5225;
    let n = SLICE_BYTES as f64;
    let mut sum_a = 0.0f64;
    let mut sum_b = 0.0f64;
    let mut sum_a2 = 0.0f64;
    let mut sum_b2 = 0.0f64;
    let mut sum_ab = 0.0f64;

    for (&pa, &pb) in a.iter().zip(b.iter()) {
        let va = f64::from(pa);
        let vb = f64::from(pb);
        sum_a += va;
        sum_b += vb;
        sum_a2 += va * va;
        sum_b2 += vb * vb;
        sum_ab += va * vb;
    }

    let mu_a = sum_a / n;
    let mu_b = sum_b / n;
    let var_a = (sum_a2 / n - mu_a * mu_a).max(0.0);
    let var_b = (sum_b2 / n - mu_b * mu_b).max(0.0);
    let cov = sum_ab / n - mu_a * mu_b;

    let num = (2.0 * mu_a * mu_b + C1) * (2.0 * cov + C2);
    let den = (mu_a * mu_a + mu_b * mu_b + C1) * (var_a + var_b + C2);
    if den <= 1e-12 { 1.0 } else { num / den }
}

fn compute_chroma_window(
    window: &[i16],
    sample_rate: u32,
    hann: &[f64],
    fft_buf: &mut [(f64, f64)],
) -> [f32; 12] {
    let win_len = hann.len();
    for n in 0..win_len {
        let sample = window
            .get(n)
            .map(|&s| f64::from(s) / 32768.0)
            .unwrap_or(0.0);
        fft_buf[n] = (sample * hann[n], 0.0);
    }

    fft_radix2(fft_buf);

    let mut chroma = [0.0f32; 12];
    for (k, &(re, im)) in fft_buf.iter().enumerate().take(win_len / 2).skip(1) {
        let freq = (k as f64) * (sample_rate as f64) / (win_len as f64);
        if !(60.0..=2500.0).contains(&freq) {
            continue;
        }
        let midi = 12.0 * (freq / 440.0).log2() + 69.0;
        let pc = (midi.round() as i32).rem_euclid(12) as usize;
        let power = re * re + im * im;
        chroma[pc] += power as f32;
    }

    let norm = chroma.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 1e-12 {
        for val in &mut chroma {
            *val /= norm;
        }
    }
    chroma
}

fn build_hann_window(win_len: usize) -> Vec<f64> {
    (0..win_len)
        .map(|n| 0.5 * (1.0 - (2.0 * std::f64::consts::PI * n as f64 / (win_len - 1) as f64).cos()))
        .collect()
}

fn compute_chroma_frames_from_reader<R: Read>(
    mut reader: R,
    sample_rate: u32,
    hop_secs: f32,
    max_pcm_bytes: usize,
    cancel: &AtomicBool,
) -> Vec<[f32; 12]> {
    if sample_rate == 0 || hop_secs <= 0.0 {
        return Vec::new();
    }

    let hop_samples = ((hop_secs * sample_rate as f32).round() as usize).max(1);
    let win_len = CHROMA_WIN_SAMPLES;
    let hann = build_hann_window(win_len);
    let mut fft_buf = vec![(0.0f64, 0.0f64); win_len];

    let mut frames = Vec::new();
    let mut sample_buf: Vec<i16> = Vec::with_capacity(win_len + 8192);
    let mut odd_byte: Option<u8> = None;
    let mut bytes_read = 0usize;
    let mut chunk = [0u8; 16 * 1024];

    loop {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let remaining = max_pcm_bytes.saturating_sub(bytes_read);
        if remaining == 0 {
            // Drain excess PCM bytes to EOF to avoid SIGPIPE in ffmpeg.
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            break;
        }
        let to_read = remaining.min(chunk.len());
        let n = match reader.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        bytes_read = bytes_read.saturating_add(n);

        let mut slice = &chunk[..n];
        if let Some(prev) = odd_byte.take()
            && let Some((&first, rest)) = slice.split_first()
        {
            sample_buf.push(i16::from_le_bytes([prev, first]));
            slice = rest;
        }
        let (pairs, rem) = slice.as_chunks::<2>();
        sample_buf.extend(pairs.iter().map(|c| i16::from_le_bytes(*c)));
        if let Some(&b) = rem.first() {
            odd_byte = Some(b);
        }

        while sample_buf.len() >= win_len {
            let chroma =
                compute_chroma_window(&sample_buf[..win_len], sample_rate, &hann, &mut fft_buf);
            frames.push(chroma);
            sample_buf.drain(..hop_samples);
        }
    }

    if frames.is_empty() && !sample_buf.is_empty() {
        frames.push(compute_chroma_window(
            &sample_buf,
            sample_rate,
            &hann,
            &mut fft_buf,
        ));
    }

    frames
}

/// Computes L2-normalized 12-band pitch-class chroma frames over mono `s16le` PCM samples.
pub fn compute_chroma_frames(pcm_s16le: &[i16], sample_rate: u32, hop_secs: f32) -> Vec<[f32; 12]> {
    if pcm_s16le.is_empty() || sample_rate == 0 || hop_secs <= 0.0 {
        return Vec::new();
    }

    let hop_samples = ((hop_secs * sample_rate as f32).round() as usize).max(1);
    let win_len = CHROMA_WIN_SAMPLES;
    let hann = build_hann_window(win_len);

    let frame_count = if pcm_s16le.len() < win_len {
        1
    } else {
        (pcm_s16le.len() - win_len) / hop_samples + 1
    };

    let mut frames = Vec::with_capacity(frame_count);
    let mut fft_buf = vec![(0.0f64, 0.0f64); win_len];

    for f_idx in 0..frame_count {
        let start = f_idx * hop_samples;
        let end = (start + win_len).min(pcm_s16le.len());
        frames.push(compute_chroma_window(
            &pcm_s16le[start..end],
            sample_rate,
            &hann,
            &mut fft_buf,
        ));
    }

    frames
}

/// Pure-Rust in-place radix-2 Cooley-Tukey FFT (`buf.len()` must be a power of 2).
fn fft_radix2(buf: &mut [(f64, f64)]) {
    let n = buf.len();
    debug_assert!(n.is_power_of_two());

    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }

    let mut len = 2usize;
    while len <= n {
        let half = len / 2;
        let angle = -2.0 * std::f64::consts::PI / (len as f64);
        let wlen = (angle.cos(), angle.sin());
        let mut i = 0usize;
        while i < n {
            let mut w = (1.0f64, 0.0f64);
            for k in 0..half {
                let u = buf[i + k];
                let t_raw = buf[i + k + half];
                let v = (t_raw.0 * w.0 - t_raw.1 * w.1, t_raw.0 * w.1 + t_raw.1 * w.0);
                buf[i + k] = (u.0 + v.0, u.1 + v.1);
                buf[i + k + half] = (u.0 - v.0, u.1 - v.1);
                w = (w.0 * wlen.0 - w.1 * wlen.1, w.0 * wlen.1 + w.1 * wlen.0);
            }
            i += len;
        }
        len <<= 1;
    }
}

/// Finds the best alignment offset `(offset_secs, similarity_pct)` of `short_chroma` inside
/// `long_chroma` using sliding normalized cosine cross-correlation with precomputed zero-energy
/// flags and exact upper-bound early-exit pruning.
pub fn align_chroma_subclip(
    short_chroma: &[[f32; 12]],
    long_chroma: &[[f32; 12]],
    hop_secs: f32,
    min_sim_pct: f32,
) -> Option<(f32, f32)> {
    if short_chroma.is_empty()
        || long_chroma.is_empty()
        || short_chroma.len() > long_chroma.len()
        || hop_secs <= 0.0
    {
        return None;
    }

    let m = short_chroma.len();
    let max_start = long_chroma.len() - m;

    // Precompute zero-energy masks once instead of repeating 24 float ops per inner step.
    let short_zero: Vec<bool> = short_chroma
        .iter()
        .map(|f| f.iter().map(|v| v * v).sum::<f32>() <= 1e-12)
        .collect();
    let long_zero: Vec<bool> = long_chroma
        .iter()
        .map(|f| f.iter().map(|v| v * v).sum::<f32>() <= 1e-12)
        .collect();

    let m_f32 = m as f32;
    let min_sum_needed = ((min_sim_pct / 100.0) * m_f32) - 1e-4;
    let mut best_start = 0usize;
    let mut best_sum = -1.0f32;

    for start in 0..=max_start {
        let cutoff = best_sum.max(min_sum_needed);
        let mut sim_sum = 0.0f32;
        let l_slice = &long_chroma[start..start + m];
        let lz_slice = &long_zero[start..start + m];
        let mut pruned = false;

        for i in 0..m {
            let s_zero = short_zero[i];
            let l_zero = lz_slice[i];
            let frame_sim = if s_zero && l_zero {
                1.0
            } else if s_zero || l_zero {
                0.0
            } else {
                // Chroma frames are already L2-normalized to unit length by `compute_chroma_frames`.
                let s = &short_chroma[i];
                let l = &l_slice[i];
                let dot = s[0] * l[0]
                    + s[1] * l[1]
                    + s[2] * l[2]
                    + s[3] * l[3]
                    + s[4] * l[4]
                    + s[5] * l[5]
                    + s[6] * l[6]
                    + s[7] * l[7]
                    + s[8] * l[8]
                    + s[9] * l[9]
                    + s[10] * l[10]
                    + s[11] * l[11];
                dot.clamp(0.0, 1.0)
            };
            sim_sum += frame_sim;
            // Exact upper bound: each remaining frame can contribute at most 1.0.
            let remaining = (m - 1 - i) as f32;
            if sim_sum + remaining < cutoff {
                pruned = true;
                break;
            }
        }
        if !pruned && sim_sum > best_sum {
            best_sum = sim_sum;
            best_start = start;
        }
    }

    if best_sum < 0.0 {
        return None;
    }
    let sim_pct = ((best_sum / m_f32) * 100.0).clamp(0.0, 100.0);
    if sim_pct >= min_sim_pct {
        Some((best_start as f32 * hop_secs, sim_pct))
    } else {
        None
    }
}

fn encode_video_signature_blob(sig: &VideoSignature) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(16 + 8 + TEMPORAL_SLICES * (8 + SLICE_BYTES) + sig.chroma.len() * 48);
    out.extend_from_slice(VIDEO_SIG_MAGIC);
    out.push(VIDEO_SIG_VERSION);
    out.push(u8::from(sig.has_chroma));
    out.extend_from_slice(&sig.dct_hash.to_bytes());
    for &h in &sig.slice_hashes {
        out.extend_from_slice(&h.to_le_bytes());
    }
    for thumb in &sig.slice_thumbs {
        out.extend_from_slice(thumb);
    }
    out.extend_from_slice(&(sig.chroma.len() as u32).to_le_bytes());
    for frame in &sig.chroma {
        for &val in frame {
            out.extend_from_slice(&val.to_le_bytes());
        }
    }
    out
}

fn decode_video_signature_blob(blob: &[u8]) -> Option<VideoSignature> {
    let fixed_len = 6 + 8 + TEMPORAL_SLICES * (8 + SLICE_BYTES) + 4;
    if blob.len() < fixed_len || &blob[0..4] != VIDEO_SIG_MAGIC || blob[4] != VIDEO_SIG_VERSION {
        return None;
    }
    let has_chroma = blob[5] != 0;
    let dct_hash = BitHash::from_bytes(64, &blob[6..14])?;
    let mut pos = 14usize;

    let mut slice_hashes = [0u64; TEMPORAL_SLICES];
    for slot in &mut slice_hashes {
        *slot = u64::from_le_bytes(blob[pos..pos + 8].try_into().ok()?);
        pos += 8;
    }

    let mut slice_thumbs = [[0u8; SLICE_BYTES]; TEMPORAL_SLICES];
    for thumb in &mut slice_thumbs {
        thumb.copy_from_slice(&blob[pos..pos + SLICE_BYTES]);
        pos += SLICE_BYTES;
    }

    let chroma_len = u32::from_le_bytes(blob[pos..pos + 4].try_into().ok()?) as usize;
    pos += 4;
    let expected_chroma_bytes = chroma_len.checked_mul(12 * 4)?;
    if blob.len() != pos + expected_chroma_bytes {
        return None;
    }

    let mut chroma = Vec::with_capacity(chroma_len);
    for _ in 0..chroma_len {
        let mut frame = [0.0f32; 12];
        for slot in &mut frame {
            *slot = f32::from_le_bytes(blob[pos..pos + 4].try_into().ok()?);
            pos += 4;
        }
        chroma.push(frame);
    }

    Some(VideoSignature {
        dct_hash,
        slice_hashes,
        slice_thumbs,
        chroma,
        has_chroma,
    })
}

fn durations_within_tolerance(a_ms: Option<u64>, b_ms: Option<u64>, tol_pct: f32) -> bool {
    let (Some(da), Some(db)) = (a_ms, b_ms) else {
        return true;
    };
    if da == 0 || db == 0 {
        return true;
    }
    let max_d = da.max(db) as f64;
    let diff_pct = ((da as f64 - db as f64).abs() / max_d) * 100.0;
    diff_pct <= f64::from(tol_pct)
}

fn video_cache_hash_type(cut_ends: bool) -> &'static str {
    if cut_ends {
        "3d_dct_cut"
    } else {
        "3d_dct_full"
    }
}

fn is_video_ext_str(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "m4v"
            | "mkv"
            | "avi"
            | "mov"
            | "wmv"
            | "flv"
            | "webm"
            | "mpg"
            | "mpeg"
            | "m2ts"
            | "mts"
            | "ts"
            | "vob"
            | "3gp"
            | "ogv"
            | "divx"
            | "asf"
            | "rmvb"
    )
}

fn is_video_name_bytes(name_bytes: &[u8]) -> bool {
    let Some(dot) = name_bytes.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let Ok(ext) = std::str::from_utf8(&name_bytes[dot + 1..]) else {
        return false;
    };
    is_video_ext_str(ext)
}

fn is_video_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    is_video_ext_str(ext)
}

fn path_has_dsm_internal(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(n) => matches!(
            n.to_string_lossy().as_ref(),
            "@SynoResource"
                | "#snapshot"
                | "@sharesnap"
                | "@docker"
                | "@synologydrive"
                | "@appstore"
                | "@appdata"
                | "@database"
                | "@ActiveBackup"
                | "@iSCSI"
        ),
        _ => false,
    })
}

fn combine_mtime_ns(sec: i64, nsec: u32) -> i64 {
    sec.saturating_mul(1_000_000_000)
        .saturating_add(i64::from(nsec))
}

fn ordered_pair(a: usize, b: usize) -> (usize, usize) {
    if a <= b { (a, b) } else { (b, a) }
}

fn median_f64(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    values.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        let lower = values[..mid]
            .iter()
            .copied()
            .max_by(|a, b| a.total_cmp(b))
            .unwrap_or(values[mid]);
        (lower + values[mid]) * 0.5
    }
}

struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra == rb {
            return;
        }
        match self.rank[ra].cmp(&self.rank[rb]) {
            std::cmp::Ordering::Less => self.parent[ra] = rb,
            std::cmp::Ordering::Greater => self.parent[rb] = ra,
            std::cmp::Ordering::Equal => {
                self.parent[rb] = ra;
                self.rank[ra] = self.rank[ra].saturating_add(1);
            }
        }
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
        emit_cancelled(
            stage,
            files_done,
            files_total,
            bytes_hashed,
            pool_mode,
            on_progress,
        );
        return true;
    }
    false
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::*;
    use crate::models::ScanOptions;
    use crate::platform::MockPlatform;
    use crate::scanner::Scanner;

    fn make_synthetic_frame(
        seed_phase: f64,
        brightness: f64,
        noise_amp: f64,
    ) -> [u8; KEYFRAME_BYTES] {
        let mut frame = [0u8; KEYFRAME_BYTES];
        let cx = 0.5 + 0.25 * (seed_phase * 0.8).cos();
        let cy = 0.5 + 0.25 * (seed_phase * 0.6).sin();
        for y in 0..KEYFRAME_SIDE {
            for x in 0..KEYFRAME_SIDE {
                let fx = x as f64 / KEYFRAME_SIDE as f64;
                let fy = y as f64 / KEYFRAME_SIDE as f64;
                let dx = fx - cx;
                let dy = fy - cy;
                let blob = if dx * dx + dy * dy < 0.08 { 95.0 } else { 0.0 };
                let diag = ((fx * 5.0 + fy * 3.5 + seed_phase).sin() * 0.5 + 0.5) * 85.0;
                let bg = (1.0 - fy) * 45.0 + fx * 30.0;
                let hash = ((x * 31 + y * 17 + (seed_phase * 100.0) as usize) % 11) as f64 - 5.0;
                let val = (blob + diag + bg + brightness + hash * noise_amp)
                    .round()
                    .clamp(0.0, 255.0);
                frame[y * KEYFRAME_SIDE + x] = val as u8;
            }
        }
        frame
    }

    fn make_synthetic_sequence(
        count: usize,
        offset: f64,
        brightness: f64,
        noise: f64,
    ) -> Vec<[u8; KEYFRAME_BYTES]> {
        (0..count)
            .map(|i| make_synthetic_frame(offset + (i as f64) * 0.35, brightness, noise))
            .collect()
    }

    fn generate_multitone_pcm(duration_secs: f32, sample_rate: u32) -> Vec<i16> {
        let total = (duration_secs * sample_rate as f32) as usize;
        // Distinct chord progression per 1-second slice so every time window has a unique chroma profile.
        let chord_freqs: &[(f64, f64)] = &[
            (261.63, 329.63), // C4 + E4
            (293.66, 349.23), // D4 + F4
            (329.63, 392.00), // E4 + G4
            (349.23, 440.00), // F4 + A4
            (392.00, 493.88), // G4 + B4
            (440.00, 523.25), // A4 + C5
            (493.88, 587.33), // B4 + D5
            (523.25, 659.25), // C5 + E5
            (277.18, 369.99), // C#4 + F#4
            (311.13, 415.30), // D#4 + G#4
            (369.99, 466.16), // F#4 + A#4
            (415.30, 554.37), // G#4 + C#5
        ];

        (0..total)
            .map(|n| {
                let t = n as f64 / sample_rate as f64;
                let sec_idx = (t.floor() as usize).min(chord_freqs.len() - 1);
                let (f1, f2) = chord_freqs[sec_idx];
                let sig = 0.45 * (2.0 * std::f64::consts::PI * f1 * t).sin()
                    + 0.40 * (2.0 * std::f64::consts::PI * f2 * t).sin();
                (sig * 28_000.0).round().clamp(-32767.0, 32767.0) as i16
            })
            .collect()
    }

    #[test]
    fn parse_ffmpeg_metadata_extracts_streams_and_handles_edge_cases() {
        let stderr = "\
Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'file:/volume1/media/clip.mp4':
  Metadata:
    major_brand     : isom
  Duration: 00:02:15.48, start: 0.000000, bitrate: 2450 kb/s
  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive), 1920x1080 [SAR 1:1 DAR 16:9], 2318 kb/s, 29.97 fps
  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 128 kb/s
";
        let meta = parse_ffmpeg_metadata(stderr);
        assert_eq!(meta.duration_ms, Some(135_480));
        assert_eq!(meta.width, Some(1920));
        assert_eq!(meta.height, Some(1080));
        assert_eq!(meta.codec.as_deref(), Some("h264"));
        assert_eq!(meta.bitrate, Some(2450));
        assert!(meta.has_video);
        assert!(meta.has_audio);
        assert!(!meta.corrupt);

        // Video without audio and bitrate only on video stream.
        let silent_stderr = "\
  Duration: 00:00:42.5, start: 0.000000, bitrate: N/A
  Stream #0:0: Video: hevc (Main), yuv420p, 1280x720, 1400 kb/s, 24 fps
";
        let silent = parse_ffmpeg_metadata(silent_stderr);
        assert_eq!(silent.duration_ms, Some(42_500));
        assert_eq!(silent.width, Some(1280));
        assert_eq!(silent.height, Some(720));
        assert_eq!(silent.codec.as_deref(), Some("hevc"));
        assert_eq!(silent.bitrate, Some(1400));
        assert!(silent.has_video);
        assert!(!silent.has_audio);
        assert!(!silent.corrupt);

        // Audio-only file (no video stream).
        let audio_only = "\
  Duration: 00:03:10.00, bitrate: 320 kb/s
  Stream #0:0: Audio: mp3, 44100 Hz, stereo, 320 kb/s
";
        let a = parse_ffmpeg_metadata(audio_only);
        assert!(!a.has_video);
        assert!(a.has_audio);

        // Corrupt container stderr.
        let corrupt = "file:/bad.mp4: Invalid data found when processing input\n";
        let c = parse_ffmpeg_metadata(corrupt);
        assert!(!c.has_video);
        assert!(c.corrupt);
        assert!(c.corrupt_reason.is_some());
    }

    #[test]
    fn parse_hwaccels_extracts_vaapi_and_qsv() {
        let out = "Hardware acceleration methods:\nvaapi\nqsv\ncuda\n\n";
        assert_eq!(parse_hwaccels_output(out), vec!["vaapi", "qsv", "cuda"]);
    }

    #[test]
    fn bundled_ffmpeg_search_order_prefers_exe_dir_then_path_then_fallbacks() {
        let tmp = TempDir::new().unwrap();
        let exe_dir = tmp.path().join("exe");
        let path_dir = tmp.path().join("bin");
        let fb_dir = tmp.path().join("fb");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&path_dir).unwrap();
        fs::create_dir_all(&fb_dir).unwrap();

        let make_exec = |p: &Path| {
            fs::write(p, b"#!/bin/sh\nexit 0\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        };

        let fb_bin = fb_dir.join("ffmpeg");
        make_exec(&fb_bin);
        let found_fb =
            find_ffmpeg_binary_in(Some(&exe_dir), Some(path_dir.as_os_str()), &[&fb_bin]);
        assert_eq!(found_fb.as_deref(), Some(fb_bin.as_path()));

        let path_bin = path_dir.join("ffmpeg");
        make_exec(&path_bin);
        let found_path =
            find_ffmpeg_binary_in(Some(&exe_dir), Some(path_dir.as_os_str()), &[&fb_bin]);
        assert_eq!(found_path.as_deref(), Some(path_bin.as_path()));

        let exe_amd64 = exe_dir.join("ffmpeg-amd64");
        make_exec(&exe_amd64);
        let found_exe_arch =
            find_ffmpeg_binary_in(Some(&exe_dir), Some(path_dir.as_os_str()), &[&fb_bin]);
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(found_exe_arch.as_deref(), Some(exe_amd64.as_path()));
        } else {
            assert_eq!(found_exe_arch.as_deref(), Some(path_bin.as_path()));
        }

        // Unrunnable binary in exe_dir must be skipped in favor of runnable PATH ffmpeg.
        let bad_exe = exe_dir.join("ffmpeg");
        fs::write(&bad_exe, b"#!/bin/sh\nexit 1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bad_exe, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let skipped_bad =
            find_ffmpeg_binary_in(Some(&exe_dir), Some(path_dir.as_os_str()), &[&fb_bin]);
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(skipped_bad.as_deref(), Some(exe_amd64.as_path()));
        } else {
            assert_eq!(skipped_bad.as_deref(), Some(path_bin.as_path()));
        }

        let exe_bin = exe_dir.join("ffmpeg");
        make_exec(&exe_bin);
        let found_exe =
            find_ffmpeg_binary_in(Some(&exe_dir), Some(path_dir.as_os_str()), &[&fb_bin]);
        assert_eq!(found_exe.as_deref(), Some(exe_bin.as_path()));
    }

    #[test]
    fn dct_3d_hash_matches_brightened_noisy_and_rejects_unrelated() {
        let base = make_synthetic_sequence(24, 0.0, 0.0, 0.0);
        let brightened_noisy = make_synthetic_sequence(24, 0.0, 22.0, 0.8);
        let unrelated: Vec<[u8; KEYFRAME_BYTES]> = (0..24)
            .map(|t| {
                let mut f = [0u8; KEYFRAME_BYTES];
                for y in 0..KEYFRAME_SIDE {
                    for x in 0..KEYFRAME_SIDE {
                        let checker = ((x / 2 + y / 2 + t) % 2) == 0;
                        f[y * KEYFRAME_SIDE + x] = if checker { 230 } else { 20 };
                    }
                }
                f
            })
            .collect();

        let h_base = compute_3d_dct_hash(&base);
        let h_bright = compute_3d_dct_hash(&brightened_noisy);
        let h_unrel = compute_3d_dct_hash(&unrelated);

        let dist_match = h_base.hamming_distance(&h_bright);
        let dist_unrel = h_base.hamming_distance(&h_unrel);
        assert!(
            dist_match <= 4,
            "expected brightened/noisy match distance <= 4, got {dist_match}"
        );
        assert!(
            dist_unrel >= 16,
            "expected unrelated sequence distance >= 16, got {dist_unrel}"
        );

        let (ha, sa) = compute_temporal_slice_data(&base);
        let (hb, sb) = compute_temporal_slice_data(&brightened_noisy);
        let (ahash_sim, ssim) = temporal_frame_similarity(&ha, &sa, &hb, &sb);
        assert!(ahash_sim >= 85.0, "ahash_sim={ahash_sim}");
        assert!(ssim >= 0.70, "ssim={ssim}");
    }

    #[test]
    fn cut_ends_trims_five_percent_only_when_enabled_and_at_least_30s() {
        let frames = make_synthetic_sequence(40, 0.0, 0.0, 0.0);

        // >= 30s with cut_ends=true drops 5% (2 frames) from start and end -> 36 frames.
        let trimmed = trim_end_frames(&frames, Some(30_000), true);
        assert_eq!(trimmed.len(), 36);
        assert_eq!(trimmed[0], frames[2]);
        assert_eq!(trimmed[35], frames[37]);

        // < 30s keeps all 40 frames even with cut_ends=true.
        let short = trim_end_frames(&frames, Some(29_999), true);
        assert_eq!(short.len(), 40);

        // cut_ends=false keeps all 40 frames even when >= 30s.
        let disabled = trim_end_frames(&frames, Some(60_000), false);
        assert_eq!(disabled.len(), 40);
    }

    #[test]
    fn chroma_subclip_alignment_recovers_4s_offset_with_noise_and_scaling() {
        let full_pcm = generate_multitone_pcm(12.0, AUDIO_SAMPLE_RATE);
        let start_sample = (4.0 * AUDIO_SAMPLE_RATE as f32) as usize;
        let len_samples = (4.0 * AUDIO_SAMPLE_RATE as f32) as usize;
        let clip_pcm: Vec<i16> = full_pcm[start_sample..start_sample + len_samples]
            .iter()
            .enumerate()
            .map(|(i, &s)| {
                let noise = ((i * 73 % 201) as f32 - 100.0) * 1.5;
                ((s as f32) * 0.75 + noise).round().clamp(-32767.0, 32767.0) as i16
            })
            .collect();

        let long_chroma = compute_chroma_frames(&full_pcm, AUDIO_SAMPLE_RATE, CHROMA_HOP_SECS);
        let short_chroma = compute_chroma_frames(&clip_pcm, AUDIO_SAMPLE_RATE, CHROMA_HOP_SECS);
        assert!(!long_chroma.is_empty());
        assert!(!short_chroma.is_empty());

        let aligned = align_chroma_subclip(&short_chroma, &long_chroma, CHROMA_HOP_SECS, 80.0);
        let (offset_secs, sim_pct) = aligned.expect("sub-clip should align with >= 80% similarity");
        assert!(
            (offset_secs - 4.0).abs() <= 0.5,
            "expected offset near 4.0s, got {offset_secs}s"
        );
        assert!(sim_pct >= 90.0, "expected high similarity, got {sim_pct}%");
    }

    #[test]
    fn video_keep_policy_prefers_full_duration_then_resolution_then_bitrate() {
        let mut subclip_1080 = DuplicateItem::new(
            "/videos/a_subclip_20s_1080p.mp4".into(),
            "a_subclip_20s_1080p.mp4".into(),
            25_000_000,
            25_000_000,
            100,
            1,
            1,
            false,
        );
        subclip_1080.duration_ms = Some(20_000);
        subclip_1080.width = Some(1920);
        subclip_1080.height = Some(1080);
        subclip_1080.bitrate = Some(8_000);
        subclip_1080.clip_offset_secs = Some(15.0);

        let mut reencode_720 = DuplicateItem::new(
            "/videos/b_full_60s_720p.mp4".into(),
            "b_full_60s_720p.mp4".into(),
            30_000_000,
            30_000_000,
            100,
            1,
            2,
            false,
        );
        reencode_720.duration_ms = Some(60_000);
        reencode_720.width = Some(1280);
        reencode_720.height = Some(720);
        reencode_720.bitrate = Some(4_000);

        let mut full_1080_low_br = DuplicateItem::new(
            "/videos/c_full_60s_1080p_low.mp4".into(),
            "c_full_60s_1080p_low.mp4".into(),
            45_000_000,
            45_000_000,
            100,
            1,
            3,
            false,
        );
        full_1080_low_br.duration_ms = Some(60_000);
        full_1080_low_br.width = Some(1920);
        full_1080_low_br.height = Some(1080);
        full_1080_low_br.bitrate = Some(5_000);

        let mut full_1080_high_br = DuplicateItem::new(
            "/videos/z_full_60s_1080p_high.mp4".into(),
            "z_full_60s_1080p_high.mp4".into(),
            60_000_000,
            60_000_000,
            200,
            1,
            4,
            false,
        );
        full_1080_high_br.duration_ms = Some(60_000);
        full_1080_high_br.width = Some(1920);
        full_1080_high_br.height = Some(1080);
        full_1080_high_br.bitrate = Some(10_000);

        let mut corrupt_huge = DuplicateItem::new(
            "/videos/0_corrupt_4k.mp4".into(),
            "0_corrupt_4k.mp4".into(),
            90_000_000,
            90_000_000,
            50,
            1,
            5,
            false,
        );
        corrupt_huge.duration_ms = Some(120_000);
        corrupt_huge.width = Some(3840);
        corrupt_huge.height = Some(2160);
        corrupt_huge.bitrate = Some(25_000);
        corrupt_huge.corrupt = true;

        let mut report = DuplicateReport {
            mode: DedupeMode::Video,
            groups: vec![DuplicateGroup {
                id: "video:test".into(),
                kind: DedupeGroupKind::Video,
                hash: "deadbeef".into(),
                mode: DedupeMode::Video,
                items: vec![
                    corrupt_huge,
                    subclip_1080,
                    reencode_720,
                    full_1080_low_br,
                    full_1080_high_br,
                ],
                ..Default::default()
            }],
            ..Default::default()
        };

        apply_keep_policy(&mut report, &KeepPolicy::default());
        let order: Vec<&str> = report.groups[0]
            .items
            .iter()
            .map(|i| i.path.as_str())
            .collect();
        assert_eq!(
            order,
            vec![
                "/videos/z_full_60s_1080p_high.mp4",
                "/videos/c_full_60s_1080p_low.mp4",
                "/videos/b_full_60s_720p.mp4",
                "/videos/a_subclip_20s_1080p.mp4",
                "/videos/0_corrupt_4k.mp4",
            ]
        );
        assert!(report.groups[0].items[0].is_keeper);
        assert!(!report.groups[0].items[3].is_keeper);
    }

    #[test]
    fn missing_ffmpeg_returns_empty_report_with_clear_warning() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("movie.mp4"), b"dummy").unwrap();
        let scanner = Scanner::new(Arc::new(MockPlatform::default()));
        let snap = scanner
            .scan_path(tmp.path(), ScanOptions::default())
            .unwrap();

        let cancel = AtomicBool::new(false);
        let caps = MediaCapabilities {
            ffmpeg_available: false,
            ffmpeg_path: None,
            ..Default::default()
        };
        let report = find_video_duplicates_with_caps(
            &cancel,
            &snap,
            &VideoDedupeParams::default(),
            None,
            &MockPlatform::default(),
            &caps,
            |_| {},
        )
        .unwrap();

        assert_eq!(report.mode, DedupeMode::Video);
        assert!(report.groups.is_empty());
        assert_eq!(
            report.warnings,
            vec!["ffmpeg not found; video deduplication requires bundled or system ffmpeg"]
        );
    }

    #[test]
    fn video_signature_blob_roundtrips_with_and_without_chroma() {
        let frames = make_synthetic_sequence(12, 0.2, 0.0, 0.0);
        let dct_hash = compute_3d_dct_hash(&frames);
        let (slice_hashes, slice_thumbs) = compute_temporal_slice_data(&frames);
        let pcm = generate_multitone_pcm(2.0, AUDIO_SAMPLE_RATE);
        let chroma = compute_chroma_frames(&pcm, AUDIO_SAMPLE_RATE, CHROMA_HOP_SECS);

        let sig = VideoSignature {
            dct_hash,
            slice_hashes,
            slice_thumbs,
            chroma: chroma.clone(),
            has_chroma: true,
        };
        let blob = encode_video_signature_blob(&sig);
        let decoded = decode_video_signature_blob(&blob).expect("valid blob");
        assert_eq!(decoded.dct_hash, dct_hash);
        assert_eq!(decoded.slice_hashes, slice_hashes);
        assert_eq!(decoded.slice_thumbs, slice_thumbs);
        assert!(decoded.has_chroma);
        assert_eq!(decoded.chroma.len(), chroma.len());
    }

    #[cfg(unix)]
    #[test]
    fn end_to_end_pipeline_matches_reencode_and_subclip_and_caches_in_sqlite() {
        use std::collections::HashSet;
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let db = Database::new_unchecked_for_test(&tmp.path().join("db")).unwrap();
        let media_dir = tmp.path().join("videos");
        let eadir = media_dir.join("@eaDir");
        fs::create_dir_all(&eadir).unwrap();

        let full_orig = media_dir.join("full_1080p.mp4");
        let full_reencode = media_dir.join("full_720p.mkv");
        let subclip = media_dir.join("subclip_4s.mp4");
        let unrelated = media_dir.join("unrelated.mp4");
        let ignored_eadir = eadir.join("full_1080p.mp4");

        fs::write(&full_orig, vec![1u8; 4096]).unwrap();
        fs::write(&full_reencode, vec![2u8; 2048]).unwrap();
        fs::write(&subclip, vec![3u8; 1024]).unwrap();
        fs::write(&unrelated, vec![4u8; 3072]).unwrap();
        fs::write(&ignored_eadir, vec![1u8; 4096]).unwrap();

        // Prepare fixture binary payloads served by a fake ffmpeg shim script.
        let fx_dir = tmp.path().join("fixtures");
        fs::create_dir_all(&fx_dir).unwrap();

        let seq_full = make_synthetic_sequence(16, 0.0, 0.0, 0.0);
        let seq_reencode = make_synthetic_sequence(16, 0.0, 15.0, 0.4);
        let seq_subclip = make_synthetic_sequence(8, 2.0, 0.0, 0.0);
        let seq_unrel: Vec<[u8; KEYFRAME_BYTES]> = (0..16)
            .map(|t| {
                let mut f = [0u8; KEYFRAME_BYTES];
                for y in 0..KEYFRAME_SIDE {
                    for x in 0..KEYFRAME_SIDE {
                        f[y * KEYFRAME_SIDE + x] = if ((x / 2 + y / 2 + t) % 2) == 0 {
                            240
                        } else {
                            15
                        };
                    }
                }
                f
            })
            .collect();

        let flatten_frames = |seq: &[[u8; KEYFRAME_BYTES]]| -> Vec<u8> {
            let mut out = Vec::with_capacity(seq.len() * KEYFRAME_BYTES);
            for f in seq {
                out.extend_from_slice(f);
            }
            out
        };
        let full_pcm = generate_multitone_pcm(12.0, AUDIO_SAMPLE_RATE);
        let start_s = (4.0 * AUDIO_SAMPLE_RATE as f32) as usize;
        let len_s = (4.0 * AUDIO_SAMPLE_RATE as f32) as usize;
        let clip_pcm = &full_pcm[start_s..start_s + len_s];
        let unrel_pcm: Vec<i16> = (0..(10 * AUDIO_SAMPLE_RATE as usize))
            .map(|n| {
                let t = n as f64 / AUDIO_SAMPLE_RATE as f64;
                ((2.0 * std::f64::consts::PI * 110.0 * t).sin() * 20_000.0) as i16
            })
            .collect();
        let pcm_to_bytes = |samples: &[i16]| -> Vec<u8> {
            let mut b = Vec::with_capacity(samples.len() * 2);
            for s in samples {
                b.extend_from_slice(&s.to_le_bytes());
            }
            b
        };

        fs::write(fx_dir.join("full_1080p.raw"), flatten_frames(&seq_full)).unwrap();
        fs::write(fx_dir.join("full_720p.raw"), flatten_frames(&seq_reencode)).unwrap();
        fs::write(fx_dir.join("subclip_4s.raw"), flatten_frames(&seq_subclip)).unwrap();
        fs::write(fx_dir.join("unrelated.raw"), flatten_frames(&seq_unrel)).unwrap();
        fs::write(fx_dir.join("full.pcm"), pcm_to_bytes(&full_pcm)).unwrap();
        fs::write(fx_dir.join("clip.pcm"), pcm_to_bytes(clip_pcm)).unwrap();
        fs::write(fx_dir.join("unrel.pcm"), pcm_to_bytes(&unrel_pcm)).unwrap();

        let shim_path = tmp.path().join("ffmpeg");
        let shim_script = format!(
            r#"#!/bin/sh
FX="{fx}"
INPUT=""
FMT=""
PREV=""
for arg in "$@"; do
  case "$PREV" in
    -i) INPUT="$arg" ;;
    -f) FMT="$arg" ;;
  esac
  PREV="$arg"
done
BASE=$(basename "$INPUT")
if [ -z "$FMT" ]; then
  case "$BASE" in
    full_1080p.mp4)
      echo "  Duration: 00:00:12.00, start: 0.000000, bitrate: 5000 kb/s" >&2
      echo "  Stream #0:0: Video: h264 (High), yuv420p, 1920x1080, 4800 kb/s" >&2
      echo "  Stream #0:1: Audio: aac, 48000 Hz, stereo, 192 kb/s" >&2
      exit 1
      ;;
    full_720p.mkv)
      echo "  Duration: 00:00:11.95, start: 0.000000, bitrate: 2200 kb/s" >&2
      echo "  Stream #0:0: Video: hevc (Main), yuv420p, 1280x720, 2000 kb/s" >&2
      echo "  Stream #0:1: Audio: aac, 48000 Hz, stereo, 128 kb/s" >&2
      exit 1
      ;;
    subclip_4s.mp4)
      echo "  Duration: 00:00:04.00, start: 0.000000, bitrate: 4500 kb/s" >&2
      echo "  Stream #0:0: Video: h264 (High), yuv420p, 1920x1080, 4300 kb/s" >&2
      echo "  Stream #0:1: Audio: aac, 48000 Hz, stereo, 192 kb/s" >&2
      exit 1
      ;;
    unrelated.mp4)
      echo "  Duration: 00:00:10.00, start: 0.000000, bitrate: 3000 kb/s" >&2
      echo "  Stream #0:0: Video: vp9, yuv420p, 1920x1080, 2800 kb/s" >&2
      echo "  Stream #0:1: Audio: opus, 48000 Hz, stereo, 128 kb/s" >&2
      exit 1
      ;;
  esac
  exit 1
fi
if [ "$FMT" = "rawvideo" ]; then
  case "$BASE" in
    full_1080p.mp4) cat "$FX/full_1080p.raw" ;;
    full_720p.mkv) cat "$FX/full_720p.raw" ;;
    subclip_4s.mp4) cat "$FX/subclip_4s.raw" ;;
    unrelated.mp4) cat "$FX/unrelated.raw" ;;
  esac
  exit 0
fi
if [ "$FMT" = "s16le" ]; then
  case "$BASE" in
    full_1080p.mp4|full_720p.mkv) cat "$FX/full.pcm" ;;
    subclip_4s.mp4) cat "$FX/clip.pcm" ;;
    unrelated.mp4) cat "$FX/unrel.pcm" ;;
  esac
  exit 0
fi
exit 1
"#,
            fx = fx_dir.display()
        );
        fs::write(&shim_path, shim_script).unwrap();
        fs::set_permissions(&shim_path, fs::Permissions::from_mode(0o755)).unwrap();

        let scanner = Scanner::new(Arc::new(MockPlatform::default()));
        let snap = scanner
            .scan_path(&media_dir, ScanOptions::default())
            .unwrap();
        let cancel = AtomicBool::new(false);
        let caps = MediaCapabilities {
            ffmpeg_available: true,
            ffmpeg_path: Some(shim_path.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let params = VideoDedupeParams {
            enable_partial_clips: true,
            min_clip_ratio_pct: 10.0,
            audio_sim_pct: 80.0,
            ..Default::default()
        };

        let r1 = find_video_duplicates_with_caps(
            &cancel,
            &snap,
            &params,
            Some(&db),
            &MockPlatform::default(),
            &caps,
            |_| {},
        )
        .unwrap();

        assert_eq!(r1.mode, DedupeMode::Video);
        assert_eq!(r1.files_hashed, 4);
        assert_eq!(r1.groups.len(), 1);

        let grp = &r1.groups[0];
        assert_eq!(grp.kind, DedupeGroupKind::Video);
        assert_eq!(grp.items.len(), 3);
        let paths: HashSet<&str> = grp.items.iter().map(|i| i.path.as_str()).collect();
        assert!(paths.contains(full_orig.to_string_lossy().as_ref()));
        assert!(paths.contains(full_reencode.to_string_lossy().as_ref()));
        assert!(paths.contains(subclip.to_string_lossy().as_ref()));
        assert!(!paths.contains(unrelated.to_string_lossy().as_ref()));
        assert!(!paths.contains(ignored_eadir.to_string_lossy().as_ref()));

        // Keeper must be full_1080p.mp4 (full duration, highest resolution, highest bitrate).
        assert_eq!(grp.items[0].path, full_orig.to_string_lossy());
        assert!(grp.items[0].is_keeper);
        assert_eq!(grp.items[0].clip_offset_secs, None);

        let sub_item = grp
            .items
            .iter()
            .find(|i| i.path == subclip.to_string_lossy())
            .unwrap();
        let offset = sub_item
            .clip_offset_secs
            .expect("sub-clip must have clip_offset_secs");
        assert!((offset - 4.0).abs() <= 0.5, "offset={offset}");

        // Second run must hit SQLite media_signatures cache with zero new decodes.
        let r2 = find_video_duplicates_with_caps(
            &cancel,
            &snap,
            &params,
            Some(&db),
            &MockPlatform::default(),
            &caps,
            |_| {},
        )
        .unwrap();
        assert_eq!(r2.files_hashed, 0);
        assert_eq!(r2.groups.len(), 1);
    }

    #[test]
    fn stitch_storyboard_frames_builds_expected_jpeg_dimensions() {
        let frames: Vec<Vec<u8>> = (0..5u8)
            .map(|idx| {
                let mut buf = vec![0u8; 160 * 90 * 3];
                for px in buf.as_chunks_mut::<3>().0 {
                    px[0] = idx.saturating_mul(40);
                    px[1] = 120;
                    px[2] = 200u8.saturating_sub(idx.saturating_mul(30));
                }
                buf
            })
            .collect();

        let jpeg_bytes = stitch_storyboard_frames(&frames, 160, 90).expect("stitch jpeg");
        assert!(jpeg_bytes.starts_with(&[0xFF, 0xD8]));
        let decoded = image::load_from_memory_with_format(&jpeg_bytes, image::ImageFormat::Jpeg)
            .expect("decode stitched storyboard jpeg");
        assert_eq!((decoded.width(), decoded.height()), (800, 90));
    }

    #[test]
    fn storyboard_tile_dims_preserve_aspect_with_even_bounds() {
        assert_eq!(
            compute_storyboard_tile_dims(Some(1920), Some(1080)),
            (160, 90)
        );
        assert_eq!(
            compute_storyboard_tile_dims(Some(1080), Some(1920)),
            (50, 90)
        );
        assert_eq!(
            compute_storyboard_tile_dims(Some(640), Some(480)),
            (120, 90)
        );
        assert_eq!(
            compute_storyboard_tile_dims(Some(1920), Some(800)),
            (160, 66)
        );
        assert_eq!(compute_storyboard_tile_dims(None, None), (160, 90));
    }

    #[cfg(unix)]
    #[test]
    fn generate_storyboard_with_mock_ffmpeg_handles_seek_short_clip_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let long_vid = tmp.path().join("portrait_long.mp4");
        let short_vid = tmp.path().join("short_clip.mp4");
        let link_vid = tmp.path().join("link.mp4");
        fs::write(&long_vid, b"long").unwrap();
        fs::write(&short_vid, b"short").unwrap();
        std::os::unix::fs::symlink(&long_vid, &link_vid).unwrap();

        let fx_dir = tmp.path().join("fx");
        fs::create_dir_all(&fx_dir).unwrap();
        // Portrait 1080x1920 -> tile_w=50, tile_h=90 -> 50*90*3 = 13500 bytes per frame
        let portrait_frame = vec![0x77u8; 50 * 90 * 3];
        fs::write(fx_dir.join("portrait.rgb"), &portrait_frame).unwrap();
        // Short 1920x1080 -> 160*90*3 = 43200 bytes per frame, 5 frames
        let short_frames = vec![0x33u8; 5 * 160 * 90 * 3];
        fs::write(fx_dir.join("short5.rgb"), &short_frames).unwrap();

        let shim = tmp.path().join("ffmpeg");
        let script = format!(
            r#"#!/bin/sh
FX="{fx}"
INPUT=""
FMT=""
PREV=""
for arg in "$@"; do
  case "$PREV" in
    -i) INPUT="$arg" ;;
    -f) FMT="$arg" ;;
  esac
  PREV="$arg"
done
BASE=$(basename "$INPUT")
if [ -z "$FMT" ]; then
  case "$BASE" in
    portrait_long.mp4)
      echo "  Duration: 00:00:10.00, start: 0.000000, bitrate: 3000 kb/s" >&2
      echo "  Stream #0:0: Video: h264 (High), yuv420p, 1080x1920, 2900 kb/s" >&2
      exit 1
      ;;
    short_clip.mp4)
      echo "  Duration: 00:00:01.20, start: 0.000000, bitrate: 2000 kb/s" >&2
      echo "  Stream #0:0: Video: h264 (High), yuv420p, 1920x1080, 1900 kb/s" >&2
      exit 1
      ;;
  esac
  exit 1
fi
if [ "$FMT" = "rawvideo" ]; then
  case "$BASE" in
    portrait_long.mp4) cat "$FX/portrait.rgb" ;;
    short_clip.mp4) cat "$FX/short5.rgb" ;;
  esac
  exit 0
fi
exit 1
"#,
            fx = fx_dir.display()
        );
        fs::write(&shim, script).unwrap();
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

        // Symlink input must be rejected via O_NOFOLLOW.
        assert!(generate_video_storyboard_with_ffmpeg(&shim, &link_vid, 5, None).is_err());

        // Long portrait video uses seek loop and produces 800x90 JPEG.
        let sb_long = generate_video_storyboard_with_ffmpeg(&shim, &long_vid, 5, None).unwrap();
        assert_eq!(sb_long.frames, 5);
        assert_eq!(sb_long.duration_ms, 10_000);
        let img_long =
            image::load_from_memory_with_format(&sb_long.jpeg_bytes, image::ImageFormat::Jpeg)
                .unwrap();
        assert_eq!((img_long.width(), img_long.height()), (800, 90));

        // Short <2s video uses single-pass fps filter and clamps frames=2 -> 3..=8 (3).
        let sb_short = generate_video_storyboard_with_ffmpeg(&shim, &short_vid, 2, None).unwrap();
        assert_eq!(sb_short.frames, 3);
        assert_eq!(sb_short.duration_ms, 1_200);
        let img_short =
            image::load_from_memory_with_format(&sb_short.jpeg_bytes, image::ImageFormat::Jpeg)
                .unwrap();
        assert_eq!((img_short.width(), img_short.height()), (480, 90));
    }

    #[cfg(not(feature = "onnx"))]
    #[test]
    fn probe_media_capabilities_reports_fallback_without_onnx_feature() {
        let caps = probe_media_capabilities();
        assert!(!caps.onnx_model_available);
        assert_eq!(caps.onnx_backend, "spatial_hog_fallback");
    }

    #[test]
    fn align_chroma_subclip_pruning_matches_exact_and_is_fast() {
        // Build a deterministic 10-minute (2400 frames at 0.25s hop) chroma sequence
        // and a 30-second (120 frames) sub-clip planted at t = 180.0s (frame 720).
        let make_frame = |seed: usize| -> [f32; 12] {
            let mut v = [0.0f32; 12];
            let mut state = (seed as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
            for slot in &mut v {
                state = state.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ (state >> 30);
                state = state.wrapping_mul(0x94D0_49BB_1331_11EB) ^ (state >> 27);
                *slot = ((state & 0xFFFF) as f32) / 65535.0;
            }
            let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            for slot in &mut v {
                *slot /= norm;
            }
            v
        };
        let long_seq: Vec<[f32; 12]> = (0..2400).map(make_frame).collect();
        let short_seq: Vec<[f32; 12]> = long_seq[720..840].to_vec();

        let started = Instant::now();
        let res = align_chroma_subclip(&short_seq, &long_seq, 0.25, 90.0);
        let elapsed = started.elapsed();

        let (offset_secs, sim_pct) = res.expect("sub-clip must align");
        assert!((offset_secs - 180.0).abs() < 1e-3, "offset={offset_secs}");
        assert!(sim_pct >= 99.9, "sim={sim_pct}");
        // Even in debug builds this completes in a few milliseconds thanks to early-exit pruning.
        assert!(
            elapsed < Duration::from_secs(2),
            "align_chroma_subclip took too long: {elapsed:?}"
        );
    }
}

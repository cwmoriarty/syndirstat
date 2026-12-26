use std::collections::HashSet;
use std::io::{Read as _, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::stream;
use serde::Deserialize;
use syndirstat_core::image_dedupe::render_oriented_image_preview;
use syndirstat_core::video_dedupe::probe_media_capabilities;
use syndirstat_core::volumes::lexical_clean;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::server::{AppState, api_error};

const MAX_IMAGE_PREVIEW_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_IMAGE_MAX_DIM: u32 = 1024;
const MIN_IMAGE_MAX_DIM: u32 = 64;
const MAX_IMAGE_MAX_DIM: u32 = 2048;
const STREAM_CHUNK_SIZE: usize = 64 * 1024;
const MEDIA_ROOTS_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub struct AllowedMediaRootsCache {
    dirty: bool,
    built_at: Option<Instant>,
    canonical_roots: Vec<PathBuf>,
    lexical_roots: Vec<PathBuf>,
}

impl Default for AllowedMediaRootsCache {
    fn default() -> Self {
        Self {
            dirty: true,
            built_at: None,
            canonical_roots: Vec::new(),
            lexical_roots: Vec::new(),
        }
    }
}

pub fn invalidate_allowed_media_roots(state: &AppState) {
    invalidate_allowed_media_roots_cache(&state.allowed_media_roots);
}

pub fn invalidate_allowed_media_roots_cache(cache: &std::sync::RwLock<AllowedMediaRootsCache>) {
    let mut guard = cache.write().expect("allowed_media_roots RwLock poisoned");
    guard.dirty = true;
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MediaImageQuery {
    pub path: Option<String>,
    pub max_dim: Option<u32>,
    pub raw: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MediaVideoQuery {
    pub path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MediaVideoStoryboardQuery {
    pub path: Option<String>,
    pub frames: Option<u8>,
}

const STORYBOARD_DEFAULT_FRAMES: u8 = 5;
const STORYBOARD_MIN_FRAMES: u8 = 3;
const STORYBOARD_MAX_FRAMES: u8 = 8;

pub async fn handle_media_capabilities() -> Response {
    match tokio::task::spawn_blocking(probe_media_capabilities).await {
        Ok(caps) => axum::Json(caps).into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub async fn handle_media_image(
    State(state): State<Arc<AppState>>,
    Query(q): Query<MediaImageQuery>,
) -> Response {
    let raw_path = q.path.unwrap_or_default();
    if raw_path.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Query parameter 'path' is required",
        );
    }

    let raw_requested = is_truthy_param(q.raw.as_deref());
    let max_dim = q
        .max_dim
        .unwrap_or(DEFAULT_IMAGE_MAX_DIM)
        .clamp(MIN_IMAGE_MAX_DIM, MAX_IMAGE_MAX_DIM);

    let _decode_permit = if !raw_requested {
        Some(
            state
                .image_decode_semaphore
                .clone()
                .acquire_owned()
                .await
                .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
        )
    } else {
        None
    };
    let _decode_permit = match _decode_permit {
        Some(Ok(p)) => Some(p),
        Some(Err(resp)) => return resp,
        None => None,
    };

    let res = tokio::task::spawn_blocking(move || {
        let (canon, lstat_meta) = resolve_confined_media_path(&state, &raw_path)?;
        let ext = canon
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let Some(raw_mime) = image_mime_for_ext(&ext) else {
            return Err((
                StatusCode::BAD_REQUEST,
                "Unsupported image file extension".to_string(),
            ));
        };

        let (file, meta) = open_verified_regular_media(&canon, &lstat_meta)?;
        if meta.len() > MAX_IMAGE_PREVIEW_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "Image exceeds maximum preview size of 64 MiB".to_string(),
            ));
        }

        let mut raw_bytes = Vec::with_capacity(meta.len().min(MAX_IMAGE_PREVIEW_BYTES) as usize);
        file.take(MAX_IMAGE_PREVIEW_BYTES)
            .read_to_end(&mut raw_bytes)
            .map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to read image file: {e}"),
                )
            })?;

        if raw_requested {
            return Ok((raw_bytes, raw_mime));
        }

        match render_oriented_image_preview(&raw_bytes, &canon, max_dim) {
            Ok((encoded, mime)) => Ok((encoded, mime)),
            Err(err) => Err((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Unable to decode image preview: {err}"),
            )),
        }
    })
    .await;

    let (bytes, mime) = match res {
        Ok(Ok(pair)) => pair,
        Ok(Err((status, msg))) => return api_error(status, msg),
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut resp = (StatusCode::OK, bytes).into_response();
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

pub async fn handle_media_video(
    State(state): State<Arc<AppState>>,
    Query(q): Query<MediaVideoQuery>,
    headers: HeaderMap,
) -> Response {
    let raw_path = q.path.unwrap_or_default();
    if raw_path.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Query parameter 'path' is required",
        );
    }

    let resolved = tokio::task::spawn_blocking(move || {
        let (canon, lstat_meta) = resolve_confined_media_path(&state, &raw_path)?;
        let ext = canon
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        let Some(mime) = video_mime_for_ext(&ext) else {
            return Err((
                StatusCode::BAD_REQUEST,
                "Unsupported video file extension".to_string(),
            ));
        };
        let (std_file, meta) = open_verified_regular_media(&canon, &lstat_meta)?;
        Ok((std_file, meta, mime))
    })
    .await;

    let (std_file, meta, mime) = match resolved {
        Ok(Ok(triple)) => triple,
        Ok(Err((status, msg))) => return api_error(status, msg),
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut file = tokio::fs::File::from_std(std_file);
    let total = meta.len();

    if let Some(range_hdr) = headers.get(header::RANGE) {
        let Ok(range_str) = range_hdr.to_str() else {
            return unsatisfiable_range_response(total);
        };
        let Ok((start, end)) = parse_byte_range(range_str, total) else {
            return unsatisfiable_range_response(total);
        };
        let len = end - start + 1;
        if let Err(e) = file.seek(SeekFrom::Start(start)).await {
            return api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to seek video: {e}"),
            );
        }

        let stream = bounded_file_stream(file, len);
        let mut resp = Response::new(Body::from_stream(stream));
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
        let resp_headers = resp.headers_mut();
        resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
        resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
        if let Ok(cr) = HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")) {
            resp_headers.insert(header::CONTENT_RANGE, cr);
        }
        if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
            resp_headers.insert(header::CONTENT_LENGTH, cl);
        }
        resp_headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=300"),
        );
        resp_headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return resp;
    }

    let stream = bounded_file_stream(file, total);
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    let resp_headers = resp.headers_mut();
    resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(cl) = HeaderValue::from_str(&total.to_string()) {
        resp_headers.insert(header::CONTENT_LENGTH, cl);
    }
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    resp_headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

enum StoryboardLookup {
    Hit(syndirstat_core::models::VideoStoryboard),
    Miss {
        canon: PathBuf,
        canon_str: String,
        mtime_ns: i128,
        size: u64,
    },
}

/// Serves a SQLite-cached or on-demand FFmpeg contact-sheet JPEG storyboard for a video.
pub async fn handle_media_video_storyboard(
    State(state): State<Arc<AppState>>,
    Query(q): Query<MediaVideoStoryboardQuery>,
) -> Response {
    let raw_path = q.path.unwrap_or_default();
    if raw_path.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Query parameter 'path' is required",
        );
    }

    let frames = match q.frames {
        None | Some(0) => STORYBOARD_DEFAULT_FRAMES,
        Some(n) => n.clamp(STORYBOARD_MIN_FRAMES, STORYBOARD_MAX_FRAMES),
    };

    let state_precheck = Arc::clone(&state);
    let raw_path_precheck = raw_path.clone();
    let precheck =
        tokio::task::spawn_blocking(move || -> Result<StoryboardLookup, (StatusCode, String)> {
            let (canon, lstat_meta) =
                resolve_confined_media_path(&state_precheck, &raw_path_precheck)?;
            let ext = canon
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if video_mime_for_ext(&ext).is_none() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Unsupported video file extension".to_string(),
                ));
            }

            let (_std_file, file_meta) = open_verified_regular_media(&canon, &lstat_meta)?;
            let mtime_ns = metadata_mtime_ns(&file_meta);
            let size = file_meta.len();
            let canon_str = canon.to_string_lossy().into_owned();
            if let Ok(Some(cached)) = state_precheck
                .db
                .get_cached_video_storyboard(&canon_str, mtime_ns, size, frames)
            {
                return Ok(StoryboardLookup::Hit(cached));
            }

            let raw_lex_str = lexical_clean(Path::new(&raw_path_precheck))
                .to_string_lossy()
                .into_owned();
            if raw_lex_str != canon_str
                && let Ok(Some(cached)) = state_precheck.db.get_cached_video_storyboard(
                    &raw_lex_str,
                    mtime_ns,
                    size,
                    frames,
                )
            {
                return Ok(StoryboardLookup::Hit(cached));
            }

            Ok(StoryboardLookup::Miss {
                canon,
                canon_str,
                mtime_ns,
                size,
            })
        })
        .await;

    let sb = match precheck {
        Ok(Ok(StoryboardLookup::Hit(cached))) => cached,
        Ok(Ok(StoryboardLookup::Miss {
            canon,
            canon_str,
            mtime_ns,
            size,
        })) => {
            let _decode_permit = match state.image_decode_semaphore.clone().acquire_owned().await {
                Ok(p) => p,
                Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };

            let state_gen = Arc::clone(&state);
            let generated = tokio::task::spawn_blocking(move || {
                if let Ok(Some(cached)) = state_gen
                    .db
                    .get_cached_video_storyboard(&canon_str, mtime_ns, size, frames)
                {
                    return Ok(cached);
                }
                let cached_duration_ms = i64::try_from(mtime_ns).ok().and_then(|mt| {
                    state_gen
                        .db
                        .get_cached_video_duration_ms(&canon_str, mt, size)
                        .ok()
                        .flatten()
                });
                let sb = syndirstat_core::video_dedupe::generate_video_storyboard(
                    &canon,
                    frames,
                    cached_duration_ms,
                )
                .map_err(|err| (StatusCode::UNPROCESSABLE_ENTITY, err))?;
                let _ = state_gen
                    .db
                    .put_cached_video_storyboard(&canon_str, mtime_ns, size, &sb);
                Ok(sb)
            })
            .await;

            match generated {
                Ok(Ok(sb)) => sb,
                Ok(Err((status, msg))) => return api_error(status, msg),
                Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            }
        }
        Ok(Err((status, msg))) => return api_error(status, msg),
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut resp = (StatusCode::OK, sb.jpeg_bytes).into_response();
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=600"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Ok(v) = HeaderValue::from_str(&sb.frames.to_string()) {
        headers.insert("x-storyboard-frames", v);
    }
    if let Ok(v) = HeaderValue::from_str(&sb.duration_ms.to_string()) {
        headers.insert("x-storyboard-duration-ms", v);
    }
    resp
}

fn unsatisfiable_range_response(total: u64) -> Response {
    let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    let headers = resp.headers_mut();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(cr) = HeaderValue::from_str(&format!("bytes */{total}")) {
        headers.insert(header::CONTENT_RANGE, cr);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

fn bounded_file_stream(
    file: tokio::fs::File,
    remaining: u64,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
    let buf = vec![0u8; STREAM_CHUNK_SIZE];
    stream::unfold(
        (file, remaining, buf),
        |(mut file, rem, mut buf)| async move {
            if rem == 0 {
                return None;
            }
            let to_read = usize::try_from(rem).unwrap_or(usize::MAX).min(buf.len());
            match file.read(&mut buf[..to_read]).await {
                Ok(0) => None,
                Ok(n) => {
                    let chunk = Bytes::copy_from_slice(&buf[..n]);
                    Some((Ok(chunk), (file, rem - n as u64, buf)))
                }
                Err(e) => Some((Err(e), (file, 0, buf))),
            }
        },
    )
}

fn is_truthy_param(val: Option<&str>) -> bool {
    matches!(
        val.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes")
    )
}

pub(crate) fn parse_byte_range(header_val: &str, total: u64) -> Result<(u64, u64), ()> {
    if total == 0 {
        return Err(());
    }
    let trimmed = header_val.trim();
    let prefix = trimmed.get(..6).ok_or(())?;
    if !prefix.eq_ignore_ascii_case("bytes=") {
        return Err(());
    }
    let spec = trimmed[6..].trim();
    if spec.is_empty() || spec.contains(',') {
        return Err(());
    }
    let (start_s, end_s) = spec.split_once('-').ok_or(())?;
    if end_s.contains('-') {
        return Err(());
    }
    let start_s = start_s.trim();
    let end_s = end_s.trim();

    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().map_err(|_| ())?;
        if suffix == 0 {
            return Err(());
        }
        let start = total.saturating_sub(suffix);
        return Ok((start, total - 1));
    }

    let start: u64 = start_s.parse().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }

    if end_s.is_empty() {
        return Ok((start, total - 1));
    }

    let end: u64 = end_s.parse().map_err(|_| ())?;
    if start > end {
        return Err(());
    }
    Ok((start, end.min(total - 1)))
}

fn get_allowed_roots(state: &AppState) -> (Vec<PathBuf>, Vec<PathBuf>) {
    {
        let guard = state
            .allowed_media_roots
            .read()
            .expect("allowed_media_roots RwLock poisoned");
        if !guard.dirty
            && guard
                .built_at
                .is_some_and(|t| t.elapsed() < MEDIA_ROOTS_CACHE_TTL)
        {
            return (guard.canonical_roots.clone(), guard.lexical_roots.clone());
        }
    }

    let (canonical_roots, lexical_roots) = collect_allowed_roots(state);
    let mut guard = state
        .allowed_media_roots
        .write()
        .expect("allowed_media_roots RwLock poisoned");
    guard.canonical_roots = canonical_roots.clone();
    guard.lexical_roots = lexical_roots.clone();
    guard.dirty = false;
    guard.built_at = Some(Instant::now());
    (canonical_roots, lexical_roots)
}

fn collect_allowed_roots(state: &AppState) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut raw_roots = Vec::<PathBuf>::new();

    if let Some(active) = state
        .active_scan_root
        .lock()
        .expect("active_scan_root mutex poisoned")
        .clone()
    {
        raw_roots.push(active);
    }

    if let Some(latest) = state.scanner.latest_result() {
        raw_roots.push(PathBuf::from(latest.root_path));
    }

    if let Some(dedupe_root) = state
        .latest_dedupe
        .lock()
        .expect("latest_dedupe mutex poisoned")
        .as_ref()
        .map(|r| r.root_path.clone())
        .filter(|s| !s.is_empty())
    {
        raw_roots.push(PathBuf::from(dedupe_root));
    }

    for configured in &state.base_scan_roots {
        raw_roots.push(configured.clone());
    }

    if let Ok(snaps) = state.db.list_snapshots(500) {
        for snap in snaps {
            if !snap.root_path.is_empty() {
                raw_roots.push(PathBuf::from(snap.root_path));
            }
        }
    }

    if let Ok(schedules) = state.db.list_schedules() {
        for sched in schedules {
            if !sched.path.is_empty() {
                raw_roots.push(PathBuf::from(sched.path));
            }
        }
    }

    if state.base_scan_roots.is_empty() {
        for i in 1..=32 {
            let p = PathBuf::from(format!("/volume{i}"));
            if p.is_dir() {
                raw_roots.push(p);
            }
        }
        for i in 1..=8 {
            let p = PathBuf::from(format!("/volumeUSB{i}"));
            if p.is_dir() {
                raw_roots.push(p);
            }
        }
    }

    let base_canon: Vec<PathBuf> = state
        .base_scan_roots
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    let base_lex: Vec<PathBuf> = state
        .base_scan_roots
        .iter()
        .filter(|p| p.is_absolute())
        .map(|p| lexical_clean(p))
        .collect();
    let enforce_base_roots = !state.base_scan_roots.is_empty();

    let mut canonical_roots = Vec::new();
    let mut lexical_roots = Vec::new();
    let mut seen_canon = HashSet::new();
    let mut seen_lex = HashSet::new();

    for root in raw_roots {
        if !root.is_absolute() {
            continue;
        }
        let lex = lexical_clean(&root);
        match std::fs::canonicalize(&root) {
            Ok(canon) => {
                if enforce_base_roots && !base_canon.iter().any(|b| canon.starts_with(b)) {
                    continue;
                }
                if seen_lex.insert(lex.clone()) {
                    lexical_roots.push(lex);
                }
                if seen_canon.insert(canon.clone()) {
                    canonical_roots.push(canon);
                }
            }
            Err(_) => {
                if enforce_base_roots {
                    continue;
                }
                if seen_lex.insert(lex.clone()) {
                    lexical_roots.push(lex);
                }
            }
        }
    }

    if enforce_base_roots {
        for b in &base_lex {
            if base_canon.iter().any(|bc| {
                std::fs::canonicalize(b)
                    .ok()
                    .is_some_and(|c| c.starts_with(bc))
            }) && seen_lex.insert(b.clone())
            {
                lexical_roots.push(b.clone());
            }
        }
    }

    (canonical_roots, lexical_roots)
}

pub(crate) fn has_dsm_internal_segment(path: &Path) -> bool {
    let mut normal_segments = Vec::new();
    for comp in path.components() {
        if let Component::Normal(seg) = comp {
            let s = seg.to_string_lossy();
            let lower = s.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "@eadir"
                    | "@synoresource"
                    | "@syno_ea"
                    | "#snapshot"
                    | "@sharesnap"
                    | "@docker"
                    | "@database"
                    | "@appstore"
                    | "@synologydrive"
                    | "@appdata"
                    | "@activebackup"
                    | "@iscsi"
            ) {
                return true;
            }
            normal_segments.push(s);
        }
    }

    // Reject any `/volume*/@*` segment anywhere under a Synology volume mount.
    normal_segments.len() >= 2
        && normal_segments[0].starts_with("volume")
        && normal_segments[1].starts_with('@')
}

fn resolve_confined_media_path(
    state: &AppState,
    raw_path: &str,
) -> Result<(PathBuf, std::fs::Metadata), (StatusCode, String)> {
    let raw = Path::new(raw_path);
    if !raw.is_absolute() {
        return Err((StatusCode::BAD_REQUEST, "Path must be absolute".to_string()));
    }
    if has_dsm_internal_segment(raw) {
        return Err((
            StatusCode::FORBIDDEN,
            "DSM internal paths are forbidden".to_string(),
        ));
    }

    if let Ok(raw_lstat) = std::fs::symlink_metadata(raw)
        && raw_lstat.file_type().is_symlink()
    {
        return Err((
            StatusCode::FORBIDDEN,
            "Symlink media paths are forbidden".to_string(),
        ));
    }

    let (canonical_roots, lexical_roots) = get_allowed_roots(state);

    let canon = match std::fs::canonicalize(raw) {
        Ok(c) => c,
        Err(e) => {
            let lex = lexical_clean(raw);
            let lex_inside = lexical_roots
                .iter()
                .chain(canonical_roots.iter())
                .any(|root| lex.starts_with(root) && lex != *root);
            if !lex_inside {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Path is outside allowed scan roots".to_string(),
                ));
            }

            // Walk existing prefix components to detect symlink escapes or broken symlinks,
            // preventing a 404 vs 403 existence oracle on outside targets.
            let mut prefix = PathBuf::new();
            for comp in raw.components() {
                prefix.push(comp.as_os_str());
                match std::fs::symlink_metadata(&prefix) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            match std::fs::canonicalize(&prefix) {
                                Ok(canon_prefix) => {
                                    if has_dsm_internal_segment(&canon_prefix)
                                        || !canonical_roots
                                            .iter()
                                            .any(|r| canon_prefix.starts_with(r))
                                    {
                                        return Err((
                                            StatusCode::FORBIDDEN,
                                            "Path is outside allowed scan roots".to_string(),
                                        ));
                                    }
                                }
                                Err(_) => {
                                    return Err((
                                        StatusCode::FORBIDDEN,
                                        "Path is outside allowed scan roots".to_string(),
                                    ));
                                }
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Err(err) => {
                        return Err((
                            StatusCode::FORBIDDEN,
                            format!("Unable to access media file: {err}"),
                        ));
                    }
                }
            }

            if e.kind() == std::io::ErrorKind::NotFound {
                return Err((StatusCode::NOT_FOUND, "Media file not found".to_string()));
            }
            return Err((
                StatusCode::FORBIDDEN,
                format!("Unable to access media file: {e}"),
            ));
        }
    };

    if has_dsm_internal_segment(&canon) {
        return Err((
            StatusCode::FORBIDDEN,
            "DSM internal paths are forbidden".to_string(),
        ));
    }

    let in_allowed_root = canonical_roots
        .iter()
        .any(|root| canon.starts_with(root) && canon != *root);
    if !in_allowed_root {
        return Err((
            StatusCode::FORBIDDEN,
            "Path is outside allowed scan roots".to_string(),
        ));
    }

    let lstat_meta = std::fs::symlink_metadata(&canon).map_err(|e| {
        (
            StatusCode::NOT_FOUND,
            format!("Unable to stat media file: {e}"),
        )
    })?;
    if lstat_meta.file_type().is_symlink() || !lstat_meta.file_type().is_file() {
        return Err((
            StatusCode::FORBIDDEN,
            "Media path must be a regular file".to_string(),
        ));
    }

    Ok((canon, lstat_meta))
}

fn open_verified_regular_media(
    canon: &Path,
    expected_lstat: &std::fs::Metadata,
) -> Result<(std::fs::File, std::fs::Metadata), (StatusCode, String)> {
    let (file, file_meta) = syndirstat_core::platform::open_regular_nofollow(canon, false)
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                (StatusCode::NOT_FOUND, format!("Media file not found: {e}"))
            }
            std::io::ErrorKind::InvalidInput => (
                StatusCode::FORBIDDEN,
                "Media path must be a regular file".to_string(),
            ),
            _ => (
                StatusCode::FORBIDDEN,
                format!("Unable to open media file: {e}"),
            ),
        })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file_meta.dev() != expected_lstat.dev() || file_meta.ino() != expected_lstat.ino() {
            return Err((
                StatusCode::FORBIDDEN,
                "Media file changed during open".to_string(),
            ));
        }
    }

    Ok((file, file_meta))
}

fn metadata_mtime_ns(meta: &std::fs::Metadata) -> i128 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        i128::from(meta.mtime()) * 1_000_000_000
            + i128::from(meta.mtime_nsec().clamp(0, 999_999_999))
    }
    #[cfg(not(unix))]
    {
        let secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i128)
            .unwrap_or(0);
        secs * 1_000_000_000
    }
}

fn image_mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "bmp" => Some("image/bmp"),
        "tiff" | "tif" => Some("image/tiff"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

fn video_mime_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "mp4" | "m4v" => Some("video/mp4"),
        "mov" => Some("video/quicktime"),
        "mkv" => Some("video/x-matroska"),
        "webm" => Some("video/webm"),
        "avi" => Some("video/x-msvideo"),
        "mpg" | "mpeg" => Some("video/mpeg"),
        "ts" | "mts" | "m2ts" => Some("video/mp2t"),
        "wmv" => Some("video/x-ms-wmv"),
        "flv" => Some("video/x-flv"),
        "ogv" => Some("video/ogg"),
        "3gp" => Some("video/3gpp"),
        "vob" | "divx" | "asf" | "rmvb" => Some("application/octet-stream"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_range_parser_handles_open_closed_suffix_and_invalid_ranges() {
        assert_eq!(parse_byte_range("bytes=0-15", 100), Ok((0, 15)));
        assert_eq!(parse_byte_range("bytes=0-999", 100), Ok((0, 99)));
        assert_eq!(parse_byte_range("bytes=10-", 100), Ok((10, 99)));
        assert_eq!(parse_byte_range("bytes=-25", 100), Ok((75, 99)));
        assert_eq!(parse_byte_range("bytes=-500", 100), Ok((0, 99)));
        assert_eq!(parse_byte_range("BYTES=5-5", 100), Ok((5, 5)));

        assert!(parse_byte_range("bytes=100-", 100).is_err());
        assert!(parse_byte_range("bytes=20-10", 100).is_err());
        assert!(parse_byte_range("bytes=-0", 100).is_err());
        assert!(parse_byte_range("bytes=0-1,2-3", 100).is_err());
        assert!(parse_byte_range("items=0-10", 100).is_err());
        assert!(parse_byte_range("bytes=0-0", 0).is_err());
    }

    #[test]
    fn dsm_internal_segment_detector_blocks_metadata_and_volume_at_dirs() {
        assert!(has_dsm_internal_segment(Path::new(
            "/volume1/photos/@eaDir/IMG_0001.JPG/SYNOPHOTO_THUMB_M.jpg"
        )));
        assert!(has_dsm_internal_segment(Path::new(
            "/tmp/root/@SynoResource/meta"
        )));
        assert!(has_dsm_internal_segment(Path::new("/tmp/root/@syno_ea/x")));
        assert!(has_dsm_internal_segment(Path::new(
            "/volume1/share/#snapshot/GMT+00/a.png"
        )));
        assert!(has_dsm_internal_segment(Path::new(
            "/volume1/@sharesnap/x.mp4"
        )));
        assert!(has_dsm_internal_segment(Path::new(
            "/volume1/@docker/overlay/a.png"
        )));
        assert!(has_dsm_internal_segment(Path::new(
            "/volume1/@database/pg/a.png"
        )));
        assert!(has_dsm_internal_segment(Path::new(
            "/volume1/@appstore/pkg/a.png"
        )));
        assert!(has_dsm_internal_segment(Path::new(
            "/volume2/@custom/secret.png"
        )));
        assert!(!has_dsm_internal_segment(Path::new(
            "/volume1/photos/2026/IMG_0001.JPG"
        )));
        assert!(!has_dsm_internal_segment(Path::new(
            "/volume1/photos/#recycle/IMG_0001.JPG"
        )));
    }

    #[test]
    fn video_mime_covers_all_video_dedupe_extensions() {
        for ext in [
            "mp4", "m4v", "mkv", "avi", "mov", "wmv", "flv", "webm", "mpg", "mpeg", "m2ts", "mts",
            "ts", "vob", "3gp", "ogv", "divx", "asf", "rmvb",
        ] {
            assert!(
                video_mime_for_ext(ext).is_some(),
                "missing MIME mapping for video extension .{ext}"
            );
        }
        assert_eq!(video_mime_for_ext("mpg"), Some("video/mpeg"));
        assert_eq!(video_mime_for_ext("mpeg"), Some("video/mpeg"));
        assert_eq!(video_mime_for_ext("vob"), Some("application/octet-stream"));
        assert_eq!(video_mime_for_ext("txt"), None);
    }
}

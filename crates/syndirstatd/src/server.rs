use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use bytes::Bytes;
use chrono::Local;
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_util::stream;
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::json;
use syndirstat_core::archive::find_archive_duplicates;
use syndirstat_core::db::{Database, DbError};
use syndirstat_core::dedupe::find_exact_duplicates;
use syndirstat_core::image_dedupe::find_image_duplicates;
use syndirstat_core::models::{
    AppSettings, ArchiveDedupeParams, DedupeGroupKind, DedupeMode, DedupeProgress, DuplicateReport,
    ExactDedupeParams, HashAlgo, ImageDedupeParams, ScanOptions, ScanSchedule, ScanSnapshot,
    SnapshotSummary, VideoDedupeParams, now_rfc3339, now_unix_secs, unix_to_rfc3339,
};
use syndirstat_core::platform::{PlatformOps, PoolInfo, RealPlatform};
use syndirstat_core::remediate::{
    KeepPolicy, RemediationAction, RemediationOutcome, RemediationRequest, apply_keep_policy,
    execute_remediation, plan_remediation,
};
use syndirstat_core::scanner::{ScanError, Scanner};
use syndirstat_core::tree_json::{MAX_CHILDREN_PER_DIR, write_snapshot_json};
use syndirstat_core::video_dedupe::find_video_duplicates;
use syndirstat_core::volumes::{discover_volumes, lexical_clean};
use tokio::sync::{Semaphore, broadcast, watch};
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::BroadcastStream;

use crate::alerts;
use crate::auth::{AuthManager, MIN_PASSWORD_LEN, client_ip_from_request};
use crate::media;
use crate::scheduler::{ScheduledRunOutcome, Scheduler, compute_next_run};
use crate::watcher::FsWatcher;

mod embedded_web {
    include!(concat!(env!("OUT_DIR"), "/embedded_assets.rs"));
}

const MAX_BODY_LIMIT: usize = 1 << 20;

pub struct AppState {
    pub db: Arc<Database>,
    pub scanner: Arc<Scanner>,
    pub auth: Arc<AuthManager>,
    pub scheduler: Arc<Scheduler>,
    pub watcher: Option<Arc<FsWatcher>>,
    pub web_dir: Option<PathBuf>,
    pub base_scan_roots: Vec<PathBuf>,
    pub active_scan_root: Arc<Mutex<Option<PathBuf>>>,
    pub allowed_media_roots: Arc<RwLock<media::AllowedMediaRootsCache>>,
    pub image_decode_semaphore: Arc<Semaphore>,
    pub allow_local_webhooks: bool,
    pub version: String,
    pub dedupe_active: Arc<AtomicBool>,
    pub dedupe_cancel: Arc<AtomicBool>,
    pub dedupe_progress: Arc<Mutex<DedupeProgress>>,
    pub dedupe_tx: broadcast::Sender<DedupeProgress>,
    pub latest_dedupe: Arc<Mutex<Option<DuplicateReport>>>,
}

fn parse_env_scan_roots() -> Vec<PathBuf> {
    let Some(raw) = std::env::var_os("SYNDIRSTAT_SCAN_ROOTS") else {
        return Vec::new();
    };
    parse_scan_roots_os(&raw)
}

fn parse_scan_roots_os(raw: &std::ffi::OsStr) -> Vec<PathBuf> {
    std::env::split_paths(raw)
        .filter(|p| p.is_absolute())
        .map(|p| lexical_clean(&p))
        .collect()
}

impl AppState {
    #[cfg(test)]
    pub fn new(db: Arc<Database>, scanner: Arc<Scanner>, version: impl Into<String>) -> Arc<Self> {
        Self::with_options(db, scanner, None, None, version)
    }

    pub fn with_options(
        db: Arc<Database>,
        scanner: Arc<Scanner>,
        watcher: Option<Arc<FsWatcher>>,
        web_dir: Option<PathBuf>,
        version: impl Into<String>,
    ) -> Arc<Self> {
        Self::with_options_and_config(
            db,
            scanner,
            watcher,
            web_dir,
            parse_env_scan_roots(),
            alerts::allow_local_webhooks_from_env(),
            version,
        )
    }

    pub fn with_options_and_config(
        db: Arc<Database>,
        scanner: Arc<Scanner>,
        watcher: Option<Arc<FsWatcher>>,
        web_dir: Option<PathBuf>,
        base_scan_roots: Vec<PathBuf>,
        allow_local_webhooks: bool,
        version: impl Into<String>,
    ) -> Arc<Self> {
        let auth = Arc::new(AuthManager::new(Some(Arc::clone(&db))));
        let db_for_sched = Arc::clone(&db);
        let scanner_for_sched = Arc::clone(&scanner);
        let watcher_for_sched = watcher.clone();
        let active_scan_root = Arc::new(Mutex::new(None));
        let active_root_for_sched = Arc::clone(&active_scan_root);
        let allowed_media_roots = Arc::new(RwLock::new(media::AllowedMediaRootsCache::default()));
        let media_roots_for_sched = Arc::clone(&allowed_media_roots);
        let dedupe_active = Arc::new(AtomicBool::new(false));
        let dedupe_cancel = Arc::new(AtomicBool::new(false));
        let dedupe_progress = Arc::new(Mutex::new(DedupeProgress::default()));
        let (dedupe_tx, _) = broadcast::channel(64);
        let latest_dedupe = Arc::new(Mutex::new(None));

        let da_for_sched = Arc::clone(&dedupe_active);
        let dc_for_sched = Arc::clone(&dedupe_cancel);
        let dp_for_sched = Arc::clone(&dedupe_progress);
        let dtx_for_sched = dedupe_tx.clone();
        let ld_for_sched = Arc::clone(&latest_dedupe);

        let scheduler = Scheduler::new(
            Arc::clone(&db),
            Arc::clone(&scanner),
            Arc::new(move |sched| {
                let db_c = Arc::clone(&db_for_sched);
                let sc_c = Arc::clone(&scanner_for_sched);
                let wt_c = watcher_for_sched.clone();
                let ar_c = Arc::clone(&active_root_for_sched);
                let mr_c = Arc::clone(&media_roots_for_sched);
                let da_c = Arc::clone(&da_for_sched);
                let dc_c = Arc::clone(&dc_for_sched);
                let dp_c = Arc::clone(&dp_for_sched);
                let dtx_c = dtx_for_sched.clone();
                let ld_c = Arc::clone(&ld_for_sched);
                Box::pin(async move {
                    let snapshot = execute_scan_task(
                        Arc::clone(&db_c),
                        sc_c,
                        wt_c,
                        ar_c,
                        Arc::clone(&mr_c),
                        PathBuf::from(&sched.path),
                        None,
                        true,
                        allow_local_webhooks,
                    )
                    .await?;
                    if let Some(mode) = sched.auto_dedupe_mode {
                        let outcome = run_scheduled_dedupe(
                            db_c,
                            mr_c,
                            da_c,
                            dc_c,
                            dp_c,
                            dtx_c,
                            ld_c,
                            snapshot,
                            mode,
                            sched.dedupe_alert_gb,
                            allow_local_webhooks,
                        )
                        .await;
                        Ok(outcome)
                    } else {
                        Ok(ScheduledRunOutcome::default())
                    }
                })
            }),
        );
        Arc::new(Self {
            db,
            scanner,
            auth,
            scheduler,
            watcher,
            web_dir,
            base_scan_roots,
            active_scan_root,
            allowed_media_roots,
            image_decode_semaphore: Arc::new(Semaphore::new(2)),
            allow_local_webhooks,
            version: version.into(),
            dedupe_active,
            dedupe_cancel,
            dedupe_progress,
            dedupe_tx,
            latest_dedupe,
        })
    }

    pub fn start_scheduler(&self, shutdown: watch::Receiver<bool>) {
        self.scheduler.start(shutdown);
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let api_router = Router::new()
        .route("/api/health", get(handle_health))
        .route("/api/auth/status", get(handle_auth_status))
        .route("/api/auth/login", post(handle_auth_login))
        .route("/api/auth/logout", post(handle_auth_logout))
        .route("/api/auth/password", post(handle_auth_password))
        .route("/api/volumes", get(handle_volumes))
        .route("/api/scan", post(handle_scan))
        .route("/api/scan/cancel", post(handle_scan_cancel))
        .route("/api/scan/status", get(handle_scan_status))
        .route("/api/scan/events", get(handle_scan_events))
        .route("/api/scan/latest", get(handle_scan_latest))
        .route("/api/history", get(handle_history_list))
        .route("/api/history/compare", post(handle_history_compare))
        .route("/api/history/prune", post(handle_history_prune))
        .route(
            "/api/history/{id}",
            get(handle_history_item_get).delete(handle_history_item_delete),
        )
        .route(
            "/api/schedules",
            get(handle_schedules_list).post(handle_schedules_save),
        )
        .route(
            "/api/schedules/{id}",
            put(handle_schedules_update).delete(handle_schedules_delete),
        )
        .route("/api/schedules/{id}/run", post(handle_schedules_run))
        .route(
            "/api/settings",
            get(handle_settings_get)
                .post(handle_settings_save)
                .put(handle_settings_save),
        )
        .route("/api/alerts/test", post(handle_alerts_test))
        .route("/api/export", get(handle_export))
        .route("/api/bloat", get(handle_bloat))
        .route("/api/duplicates", post(handle_duplicates))
        .route("/api/duplicates/events", get(handle_duplicates_events))
        .route("/api/duplicates/cancel", post(handle_duplicates_cancel))
        .route("/api/duplicates/rank", post(handle_duplicates_rank))
        .route(
            "/api/media/capabilities",
            get(media::handle_media_capabilities),
        )
        .route("/api/media/image", get(media::handle_media_image))
        .route("/api/media/video", get(media::handle_media_video))
        .route(
            "/api/media/video/storyboard",
            get(media::handle_media_video_storyboard),
        )
        .route("/api/remediate/plan", post(handle_remediate_plan))
        .route("/api/remediate/execute", post(handle_remediate_execute))
        .route("/api/remediate/journal", get(handle_remediate_journal))
        .route("/api/{*rest}", axum::routing::any(handle_api_not_found))
        .route("/api", axum::routing::any(handle_api_not_found));

    api_router
        .fallback(handle_static_fallback)
        .with_state(Arc::clone(&state))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth_middleware,
        ))
        .layer(middleware::from_fn(csrf_middleware))
        .layer(middleware::from_fn(gzip_middleware))
        .layer(middleware::from_fn(security_headers_middleware))
}

pub(crate) fn api_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (
        status,
        axum::Json(json!({
            "success": false,
            "error": msg.into(),
        })),
    )
        .into_response()
}

async fn security_headers_middleware(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    resp
}

async fn csrf_middleware(req: Request<Body>, next: Next) -> Response {
    let method = req.method();
    if matches!(
        *method,
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    ) && !same_origin(req.headers())
    {
        return api_error(StatusCode::FORBIDDEN, "Cross-origin request rejected");
    }
    next.run(req).await
}

fn dev_cors_enabled() -> bool {
    std::env::var("SYNDIRSTAT_DEV_CORS").ok().as_deref() == Some("1")
}

fn same_origin(headers: &HeaderMap) -> bool {
    same_origin_with_dev_cors(headers, dev_cors_enabled())
}

fn same_origin_with_dev_cors(headers: &HeaderMap, allow_dev_cors: bool) -> bool {
    if let Some(sec_fetch) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && !matches!(sec_fetch.trim(), "same-origin" | "none")
    {
        return false;
    }

    let req_host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|h| normalize_host_match(h, allow_dev_cors))
        .unwrap_or_default();

    if let Some(origin_hdr) = headers.get(header::ORIGIN) {
        let Ok(origin_str) = origin_hdr.to_str() else {
            return false;
        };
        let Some(origin_host) = extract_url_host(origin_str) else {
            return false;
        };
        return !req_host.is_empty()
            && normalize_host_match(&origin_host, allow_dev_cors) == req_host;
    }

    if let Some(referer_hdr) = headers.get(header::REFERER) {
        let Ok(ref_str) = referer_hdr.to_str() else {
            return false;
        };
        let Some(ref_host) = extract_url_host(ref_str) else {
            return false;
        };
        return !req_host.is_empty() && normalize_host_match(&ref_host, allow_dev_cors) == req_host;
    }

    true
}

fn extract_url_host(raw: &str) -> Option<String> {
    let (_, after_scheme) = raw.split_once("://")?;
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit('@').next()?;
    if hostport.is_empty() {
        return None;
    }
    Some(hostport.to_string())
}

fn normalize_host_match(hostport: &str, strip_port: bool) -> String {
    if strip_port {
        host_only(hostport)
    } else {
        hostport.trim().to_ascii_lowercase()
    }
}

fn host_only(hostport: &str) -> String {
    let trimmed = hostport.trim();
    if trimmed.starts_with('[')
        && let Some(end) = trimmed.find(']')
    {
        return trimmed[1..end].to_ascii_lowercase();
    }
    if let Some((host, port)) = trimmed.rsplit_once(':')
        && !host.contains(':')
        && port.chars().all(|c| c.is_ascii_digit())
    {
        return host.to_ascii_lowercase();
    }
    trimmed.to_ascii_lowercase()
}

async fn auth_middleware(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path();
    if !state.auth.allow(path, req.headers()) {
        return api_error(StatusCode::UNAUTHORIZED, "auth_required");
    }
    next.run(req).await
}

async fn gzip_middleware(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let wants_gzip = *req.method() != Method::HEAD
        && path != "/api/scan/events"
        && path != "/api/duplicates/events"
        && !path.starts_with("/api/media/")
        && path != "/api/media"
        && req
            .headers()
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("gzip"));

    let resp = next.run(req).await;
    if !wants_gzip {
        return resp;
    }

    let status = resp.status();
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || status == StatusCode::PARTIAL_CONTENT
    {
        return resp;
    }

    let headers = resp.headers();
    if headers.contains_key(header::CONTENT_ENCODING) || headers.contains_key(header::CONTENT_RANGE)
    {
        return resp;
    }
    if let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let lower = ct.to_ascii_lowercase();
        if lower.starts_with("text/event-stream")
            || lower.starts_with("image/png")
            || lower.starts_with("image/jpeg")
            || lower.starts_with("image/webp")
        {
            return resp;
        }
    }

    let (mut parts, body) = resp.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts
        .headers
        .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    parts
        .headers
        .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));

    let encoder = GzEncoder::new(Vec::new(), Compression::fast());
    let compressed_stream = stream::unfold(
        (body, Some(encoder), false),
        |(mut body, mut enc_opt, done)| async move {
            if done {
                return None;
            }
            loop {
                match body.frame().await {
                    Some(Ok(frame)) => {
                        if let Some(data) = frame.data_ref()
                            && !data.is_empty()
                            && let Some(enc) = enc_opt.as_mut()
                        {
                            if let Err(err) = enc.write_all(data) {
                                return Some((Err(err), (body, enc_opt, true)));
                            }
                            if let Err(err) = enc.flush() {
                                return Some((Err(err), (body, enc_opt, true)));
                            }
                            let chunk = std::mem::take(enc.get_mut());
                            if !chunk.is_empty() {
                                return Some((Ok(Bytes::from(chunk)), (body, enc_opt, false)));
                            }
                        }
                    }
                    Some(Err(err)) => {
                        return Some((
                            Err(std::io::Error::other(err.to_string())),
                            (body, enc_opt, true),
                        ));
                    }
                    None => {
                        let enc = enc_opt.take()?;
                        return match enc.finish() {
                            Ok(tail) => Some((Ok(Bytes::from(tail)), (body, None, true))),
                            Err(err) => Some((Err(err), (body, None, true))),
                        };
                    }
                }
            }
        },
    );

    Response::from_parts(parts, Body::from_stream(compressed_stream))
}

async fn handle_api_not_found() -> Response {
    api_error(StatusCode::NOT_FOUND, "API endpoint not found")
}

async fn handle_health(State(state): State<Arc<AppState>>) -> Response {
    axum::Json(json!({
        "status": "healthy",
        "app": "SynDirStat",
        "version": state.version,
        "timestamp": now_unix_secs(),
    }))
    .into_response()
}

async fn handle_auth_status(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let enabled = state.auth.enabled();
    let authenticated = !enabled || state.auth.is_authenticated(&headers);
    axum::Json(json!({
        "enabled": enabled,
        "authenticated": authenticated,
    }))
    .into_response()
}

#[derive(Deserialize)]
struct LoginRequest {
    #[serde(default)]
    password: String,
}

async fn handle_auth_login(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    if !state.auth.enabled() {
        return axum::Json(json!({ "success": true })).into_response();
    }
    let ip = client_ip_from_request(&req);
    if state.auth.is_locked_out(&ip) {
        return api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again in a minute.",
        );
    }

    let body = match axum::body::to_bytes(req.into_body(), 4096).await {
        Ok(b) => b,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "Invalid request"),
    };
    let parsed: LoginRequest = serde_json::from_slice(&body).unwrap_or(LoginRequest {
        password: String::new(),
    });

    let valid = state
        .auth
        .verify_async(parsed.password)
        .await
        .unwrap_or(false);
    if !valid {
        state.auth.record_failure(&ip);
        tokio::time::sleep(Duration::from_millis(300)).await;
        return api_error(StatusCode::UNAUTHORIZED, "Incorrect password");
    }

    state.auth.clear_failures(&ip);
    let mut resp = axum::Json(json!({ "success": true })).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, state.auth.issue_cookie_header());
    resp
}

async fn handle_auth_logout(State(state): State<Arc<AppState>>) -> Response {
    let auth = Arc::clone(&state.auth);
    if let Err(e) = tokio::task::spawn_blocking(move || auth.revoke_sessions()).await {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let mut resp = axum::Json(json!({ "success": true })).into_response();
    resp.headers_mut()
        .insert(header::SET_COOKIE, AuthManager::clear_cookie_header());
    resp
}

#[derive(Deserialize)]
struct PasswordRequest {
    #[serde(default)]
    current_password: String,
    #[serde(default)]
    new_password: String,
}

async fn handle_auth_password(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let ip = client_ip_from_request(&req);
    let headers = req.headers().clone();
    let body = match axum::body::to_bytes(req.into_body(), 4096).await {
        Ok(b) => b,
        Err(_) => return api_error(StatusCode::BAD_REQUEST, "Invalid request"),
    };
    let Ok(parsed) = serde_json::from_slice::<PasswordRequest>(&body) else {
        return api_error(StatusCode::BAD_REQUEST, "Invalid request");
    };

    if state.auth.enabled() {
        if state.auth.is_locked_out(&ip) {
            return api_error(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many attempts. Try again in a minute.",
            );
        }
        let authenticated = state.auth.is_authenticated(&headers);
        let current_ok = if authenticated {
            state
                .auth
                .verify_async(parsed.current_password.clone())
                .await
                .unwrap_or(false)
        } else {
            false
        };
        if !current_ok {
            state.auth.record_failure(&ip);
            return api_error(StatusCode::UNAUTHORIZED, "Current password is incorrect");
        }
        state.auth.clear_failures(&ip);
    }

    if !parsed.new_password.is_empty() && parsed.new_password.chars().count() < MIN_PASSWORD_LEN {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Password must be at least 6 characters",
        );
    }

    if let Err(err) = state
        .auth
        .set_password_async(parsed.new_password.clone())
        .await
    {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, err);
    }

    let enabled = !parsed.new_password.is_empty();
    let mut resp = axum::Json(json!({
        "success": true,
        "enabled": enabled,
    }))
    .into_response();
    let cookie_hdr = if enabled {
        state.auth.issue_cookie_header()
    } else {
        AuthManager::clear_cookie_header()
    };
    resp.headers_mut().insert(header::SET_COOKIE, cookie_hdr);
    resp
}

async fn handle_volumes() -> Response {
    let volumes = tokio::task::spawn_blocking(|| discover_volumes(&RealPlatform))
        .await
        .unwrap_or_default();
    axum::Json(json!({
        "success": true,
        "volumes": volumes,
    }))
    .into_response()
}

#[allow(clippy::too_many_arguments)]
async fn execute_scan_task(
    db: Arc<Database>,
    scanner: Arc<Scanner>,
    watcher: Option<Arc<FsWatcher>>,
    active_scan_root: Arc<Mutex<Option<PathBuf>>>,
    allowed_media_roots: Arc<RwLock<media::AllowedMediaRootsCache>>,
    target_path: PathBuf,
    opts_override: Option<ScanOptions>,
    scheduled: bool,
    allow_local_webhooks: bool,
) -> Result<ScanSnapshot, String> {
    struct ActiveRootGuard {
        active_scan_root: Arc<Mutex<Option<PathBuf>>>,
        allowed_media_roots: Arc<RwLock<media::AllowedMediaRootsCache>>,
    }
    impl Drop for ActiveRootGuard {
        fn drop(&mut self) {
            *self
                .active_scan_root
                .lock()
                .expect("active_scan_root mutex poisoned") = None;
            media::invalidate_allowed_media_roots_cache(&self.allowed_media_roots);
        }
    }
    *active_scan_root
        .lock()
        .expect("active_scan_root mutex poisoned") = Some(target_path.clone());
    media::invalidate_allowed_media_roots_cache(&allowed_media_roots);
    let _active_root_guard = ActiveRootGuard {
        active_scan_root,
        allowed_media_roots: Arc::clone(&allowed_media_roots),
    };
    let settings = {
        let db_c = Arc::clone(&db);
        tokio::task::spawn_blocking(move || db_c.get_settings())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    };

    let clean_str = lexical_clean(&target_path).to_string_lossy().into_owned();
    let prev_snap: Option<SnapshotSummary> = {
        let db_c = Arc::clone(&db);
        let root_str = clean_str.clone();
        tokio::task::spawn_blocking(move || db_c.latest_snapshot_for_root(&root_str))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
    };

    let mut opts = opts_override.unwrap_or_else(|| ScanOptions {
        skip_snapshots: settings.skip_snapshots,
        one_filesystem: settings.one_filesystem,
        scan_dsm_internals: settings.scan_dsm_internals,
        stale_access_days: settings.stale_access_days,
        exclude_patterns: settings.exclude_patterns.clone(),
        estimated_bytes: 0,
    });

    if opts.estimated_bytes == 0
        && let Some(ref prev) = prev_snap
    {
        opts.estimated_bytes = prev.total_bytes;
    }

    let retention_days = settings.retention_days;
    let max_snapshots = settings.max_snapshots;
    let alert_cfg = settings.alerts.clone();
    let db_hook = Arc::clone(&db);
    let sc_clone = Arc::clone(&scanner);
    let path_clone = target_path.clone();

    let res = tokio::task::spawn_blocking(move || {
        sc_clone.scan_path_with_hook(&path_clone, opts, |snapshot| {
            if let Ok(saved_id) = db_hook.save_snapshot(snapshot) {
                snapshot.id = saved_id;
            }
            if retention_days > 0 || max_snapshots > 0 {
                let _ = db_hook.prune_retention(retention_days, max_snapshots);
            }
        })
    })
    .await
    .map_err(|e| e.to_string())?;

    match res {
        Ok(snapshot) => {
            if let Some(ref w) = watcher {
                w.watch_path(Path::new(&snapshot.root_path));
            }
            if scheduled && !alert_cfg.webhook_url.trim().is_empty() {
                let alert_snapshot = snapshot.clone();
                tokio::spawn(async move {
                    match alerts::evaluate_and_send_with_local_policy(
                        &alert_cfg,
                        &alert_snapshot,
                        prev_snap.as_ref(),
                        allow_local_webhooks,
                    )
                    .await
                    {
                        Ok(true) => {
                            eprintln!(
                                "[Alerts] Threshold alert delivered for {}",
                                alert_snapshot.root_path
                            );
                        }
                        Ok(false) => {}
                        Err(err) => {
                            eprintln!(
                                "[Alerts] Webhook delivery failed for {}: {err}",
                                alert_snapshot.root_path
                            );
                        }
                    }
                });
            }
            Ok(snapshot)
        }
        Err(ScanError::Cancelled) => Err("Scan cancelled".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[derive(Deserialize)]
struct StartScanRequest {
    #[serde(default)]
    path: String,
    skip_snapshots: Option<bool>,
    one_filesystem: Option<bool>,
    scan_dsm_internals: Option<bool>,
    stale_access_days: Option<u32>,
}

fn validate_scan_root_containment(
    path: &Path,
    base_scan_roots: &[PathBuf],
    allow_missing_inside_base: bool,
) -> Result<(), (StatusCode, String)> {
    if base_scan_roots.is_empty() {
        return Ok(());
    }
    if !path.is_absolute() {
        return Err((StatusCode::BAD_REQUEST, "Path must be absolute".to_string()));
    }
    let canon_bases: Vec<PathBuf> = base_scan_roots
        .iter()
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    if canon_bases.is_empty() {
        return Err((
            StatusCode::FORBIDDEN,
            "Path is outside allowed scan roots".to_string(),
        ));
    }

    match std::fs::canonicalize(path) {
        Ok(canon) => {
            if canon_bases.iter().any(|b| canon.starts_with(b)) {
                Ok(())
            } else {
                Err((
                    StatusCode::FORBIDDEN,
                    "Path is outside allowed scan roots".to_string(),
                ))
            }
        }
        Err(err) if allow_missing_inside_base && err.kind() == std::io::ErrorKind::NotFound => {
            let lex = lexical_clean(path);
            let lex_bases: Vec<PathBuf> = base_scan_roots
                .iter()
                .filter(|p| p.is_absolute())
                .map(|p| lexical_clean(p))
                .collect();
            let lex_inside = canon_bases
                .iter()
                .chain(lex_bases.iter())
                .any(|b| lex.starts_with(b));
            if !lex_inside {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Path is outside allowed scan roots".to_string(),
                ));
            }
            // Also check for any symlink ancestor escaping base_scan_roots.
            let mut prefix = PathBuf::new();
            for comp in path.components() {
                prefix.push(comp.as_os_str());
                match std::fs::symlink_metadata(&prefix) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        let Ok(canon_prefix) = std::fs::canonicalize(&prefix) else {
                            return Err((
                                StatusCode::FORBIDDEN,
                                "Path is outside allowed scan roots".to_string(),
                            ));
                        };
                        if !canon_bases.iter().any(|b| canon_prefix.starts_with(b)) {
                            return Err((
                                StatusCode::FORBIDDEN,
                                "Path is outside allowed scan roots".to_string(),
                            ));
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(_) => {
                        return Err((
                            StatusCode::FORBIDDEN,
                            "Path is outside allowed scan roots".to_string(),
                        ));
                    }
                }
            }
            Ok(())
        }
        Err(_) => Err((
            StatusCode::FORBIDDEN,
            "Path is outside allowed scan roots".to_string(),
        )),
    }
}

async fn handle_scan(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if body.len() > MAX_BODY_LIMIT {
        return api_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let Ok(req) = serde_json::from_slice::<StartScanRequest>(&body) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Invalid request: 'path' is required",
        );
    };
    let trimmed = req.path.trim();
    if trimmed.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Invalid request: 'path' is required",
        );
    }

    let raw_path = Path::new(trimmed);
    if !raw_path.is_absolute() {
        return api_error(StatusCode::BAD_REQUEST, "Path must be absolute");
    }
    if let Err((status, msg)) =
        validate_scan_root_containment(raw_path, &state.base_scan_roots, true)
    {
        return api_error(status, msg);
    }
    let clean_path = lexical_clean(raw_path);
    match std::fs::metadata(&clean_path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("Target path is not a directory: {}", clean_path.display()),
            );
        }
        Err(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "Target path does not exist or is inaccessible: {}",
                    clean_path.display()
                ),
            );
        }
    }

    if state.scanner.is_active() {
        return api_error(StatusCode::CONFLICT, "A scan is already in progress");
    }

    let opts_override = if req.skip_snapshots.is_some()
        || req.one_filesystem.is_some()
        || req.scan_dsm_internals.is_some()
        || req.stale_access_days.is_some()
    {
        let db = Arc::clone(&state.db);
        let settings = tokio::task::spawn_blocking(move || db.get_settings())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        Some(ScanOptions {
            skip_snapshots: req.skip_snapshots.unwrap_or(settings.skip_snapshots),
            one_filesystem: req.one_filesystem.unwrap_or(settings.one_filesystem),
            scan_dsm_internals: req
                .scan_dsm_internals
                .unwrap_or(settings.scan_dsm_internals),
            stale_access_days: req.stale_access_days.unwrap_or(settings.stale_access_days),
            exclude_patterns: settings.exclude_patterns,
            estimated_bytes: 0,
        })
    } else {
        None
    };

    let clean_display = clean_path.to_string_lossy().into_owned();
    let db = Arc::clone(&state.db);
    let scanner = Arc::clone(&state.scanner);
    let watcher = state.watcher.clone();
    let active_scan_root = Arc::clone(&state.active_scan_root);
    let allowed_media_roots = Arc::clone(&state.allowed_media_roots);
    let allow_local_webhooks = state.allow_local_webhooks;
    tokio::spawn(async move {
        let _ = execute_scan_task(
            db,
            scanner,
            watcher,
            active_scan_root,
            allowed_media_roots,
            clean_path,
            opts_override,
            false,
            allow_local_webhooks,
        )
        .await;
    });

    axum::Json(json!({
        "success": true,
        "message": format!("Scan initiated for {clean_display}"),
        "status": state.scanner.status(),
    }))
    .into_response()
}

async fn handle_scan_cancel(State(state): State<Arc<AppState>>) -> Response {
    state.scanner.cancel();
    axum::Json(json!({
        "success": true,
        "message": "Scan cancellation requested",
    }))
    .into_response()
}

async fn handle_scan_status(State(state): State<Arc<AppState>>) -> Response {
    axum::Json(state.scanner.status()).into_response()
}

async fn handle_scan_events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let initial_status = state.scanner.status();
    let rx = state.scanner.subscribe();

    let initial = stream::once(async move { Ok(sse_json_event(&initial_status)) });
    let updates = BroadcastStream::new(rx).filter_map(|item| match item {
        Ok(progress) => Some(Ok(sse_json_event(&progress))),
        Err(_) => None,
    });

    Sse::new(initial.chain(updates)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(25))
            .text("keepalive"),
    )
}

fn sse_json_event<T: serde::Serialize>(val: &T) -> Event {
    let json = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
    Event::default().data(json)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct TreeQuery {
    max_children: Option<usize>,
}

fn resolve_max_children(q: &TreeQuery) -> usize {
    match q.max_children {
        Some(0) | None => MAX_CHILDREN_PER_DIR,
        Some(n) => n,
    }
}

fn snapshot_etag(id: &str, max_children: usize) -> String {
    format!("W/\"{id}-{max_children}\"")
}

fn matches_etag(headers: &HeaderMap, id: &str, max_children: usize) -> bool {
    if id.is_empty() {
        return false;
    }
    let Some(raw) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let needle = format!("\"{id}-{max_children}\"");
    raw.trim() == "*" || raw.contains(&needle)
}

fn not_modified_response(id: &str, max_children: usize) -> Response {
    let mut resp = StatusCode::NOT_MODIFIED.into_response();
    if let Ok(val) = HeaderValue::from_str(&snapshot_etag(id, max_children)) {
        resp.headers_mut().insert(header::ETAG, val);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

const STREAM_CHUNK_SIZE: usize = 64 * 1024;
const STREAM_CHANNEL_CAPACITY: usize = 8;

struct BlockingChannelWriter {
    tx: tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
    buf: Vec<u8>,
}

impl BlockingChannelWriter {
    fn new(tx: tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>) -> Self {
        Self {
            tx,
            buf: Vec::with_capacity(STREAM_CHUNK_SIZE),
        }
    }

    fn send_chunk(&mut self) -> std::io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.buf, Vec::with_capacity(STREAM_CHUNK_SIZE));
        self.tx
            .blocking_send(Ok(Bytes::from(chunk)))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "client disconnected"))
    }
}

impl std::io::Write for BlockingChannelWriter {
    fn write(&mut self, mut src: &[u8]) -> std::io::Result<usize> {
        let total = src.len();
        while !src.is_empty() {
            let space = STREAM_CHUNK_SIZE.saturating_sub(self.buf.len());
            if space == 0 {
                self.send_chunk()?;
                continue;
            }
            let take = src.len().min(space);
            self.buf.extend_from_slice(&src[..take]);
            src = &src[take..];
            if self.buf.len() >= STREAM_CHUNK_SIZE {
                self.send_chunk()?;
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send_chunk()
    }
}

fn stream_blocking_writer<F>(
    content_type: &'static str,
    extra_headers: Vec<(header::HeaderName, HeaderValue)>,
    writer_fn: F,
) -> Response
where
    F: FnOnce(&mut BlockingChannelWriter) -> std::io::Result<()> + Send + 'static,
{
    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(STREAM_CHANNEL_CAPACITY);
    tokio::task::spawn_blocking(move || {
        let mut writer = BlockingChannelWriter::new(tx.clone());
        let res = writer_fn(&mut writer).and_then(|()| writer.flush());
        if let Err(err) = res
            && err.kind() != std::io::ErrorKind::BrokenPipe
        {
            let _ = tx.blocking_send(Err(err));
        }
    });

    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut resp = Response::new(Body::from_stream(body_stream));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    for (name, value) in extra_headers {
        resp.headers_mut().insert(name, value);
    }
    resp
}

fn write_snapshot_response(snap: ScanSnapshot, max_children: usize) -> Response {
    let mut extra_headers = Vec::new();
    if !snap.id.is_empty()
        && let Ok(val) = HeaderValue::from_str(&snapshot_etag(&snap.id, max_children))
    {
        extra_headers.push((header::ETAG, val));
        extra_headers.push((header::CACHE_CONTROL, HeaderValue::from_static("no-cache")));
    }
    stream_blocking_writer(
        "application/json; charset=utf-8",
        extra_headers,
        move |writer| write_snapshot_json(writer, &snap, max_children, false),
    )
}

async fn load_latest_snapshot(state: &AppState) -> Option<ScanSnapshot> {
    if let Some(snap) = state.scanner.latest_result() {
        return Some(snap);
    }
    let db = Arc::clone(&state.db);
    let loaded = tokio::task::spawn_blocking(move || {
        let summaries = db.list_snapshots(1).ok()?;
        let first = summaries.into_iter().next()?;
        db.get_snapshot(&first.id).ok()
    })
    .await
    .ok()
    .flatten()?;
    state.scanner.cache_latest_result(loaded.clone());
    Some(loaded)
}

async fn load_snapshot_by_id(state: &AppState, id: &str) -> Option<ScanSnapshot> {
    if let Some(snap) = state.scanner.latest_result().filter(|s| s.id == id) {
        return Some(snap);
    }
    let db = Arc::clone(&state.db);
    let id_clone = id.to_string();
    tokio::task::spawn_blocking(move || db.get_snapshot(&id_clone))
        .await
        .ok()
        .and_then(Result::ok)
}

async fn handle_scan_latest(
    State(state): State<Arc<AppState>>,
    Query(q): Query<TreeQuery>,
    headers: HeaderMap,
) -> Response {
    let max_children = resolve_max_children(&q);

    if let Some(snap) = state.scanner.latest_result() {
        if matches_etag(&headers, &snap.id, max_children) {
            return not_modified_response(&snap.id, max_children);
        }
        return write_snapshot_response(snap, max_children);
    }

    let db = Arc::clone(&state.db);
    let latest_id = tokio::task::spawn_blocking(move || {
        db.list_snapshots(1)
            .ok()
            .and_then(|mut s| s.drain(..).next().map(|x| x.id))
    })
    .await
    .ok()
    .flatten();

    let Some(id) = latest_id else {
        return api_error(StatusCode::NOT_FOUND, "No scan result available yet");
    };

    if matches_etag(&headers, &id, max_children) {
        return not_modified_response(&id, max_children);
    }

    let db = Arc::clone(&state.db);
    let loaded = tokio::task::spawn_blocking(move || db.get_snapshot(&id))
        .await
        .ok()
        .and_then(Result::ok);

    let Some(snap) = loaded else {
        return api_error(StatusCode::NOT_FOUND, "No scan result available yet");
    };
    state.scanner.cache_latest_result(snap.clone());
    write_snapshot_response(snap, max_children)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct HistoryListQuery {
    limit: Option<usize>,
}

async fn handle_history_list(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HistoryListQuery>,
) -> Response {
    let limit = q.limit.filter(|&l| l > 0 && l <= 500).unwrap_or(100);
    let db = Arc::clone(&state.db);
    match tokio::task::spawn_blocking(move || db.list_snapshots(limit)).await {
        Ok(Ok(snapshots)) => axum::Json(json!({
            "success": true,
            "snapshots": snapshots,
        }))
        .into_response(),
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_history_item_get(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<TreeQuery>,
    headers: HeaderMap,
) -> Response {
    if id.is_empty() || id == "compare" || id == "prune" {
        return api_error(StatusCode::BAD_REQUEST, "Invalid snapshot ID");
    }
    let max_children = resolve_max_children(&q);
    if matches_etag(&headers, &id, max_children) {
        return not_modified_response(&id, max_children);
    }

    if let Some(snap) = state.scanner.latest_result().filter(|s| s.id == id) {
        return write_snapshot_response(snap, max_children);
    }

    let db = Arc::clone(&state.db);
    let id_clone = id.clone();
    match tokio::task::spawn_blocking(move || db.get_snapshot(&id_clone)).await {
        Ok(Ok(snap)) => write_snapshot_response(snap, max_children),
        Ok(Err(DbError::NotFound(msg))) => api_error(StatusCode::NOT_FOUND, msg),
        Ok(Err(e)) => api_error(StatusCode::NOT_FOUND, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_history_item_delete(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if id.is_empty() || id == "compare" || id == "prune" {
        return api_error(StatusCode::BAD_REQUEST, "Invalid snapshot ID");
    }
    let db = Arc::clone(&state.db);
    let id_clone = id.clone();
    match tokio::task::spawn_blocking(move || db.delete_snapshot(&id_clone)).await {
        Ok(Ok(())) => {
            state.scanner.forget_latest_if_id(&id);
            media::invalidate_allowed_media_roots(&state);
            axum::Json(json!({
                "success": true,
                "message": "Snapshot deleted",
            }))
            .into_response()
        }
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
struct CompareRequest {
    #[serde(default)]
    base_id: String,
    #[serde(default)]
    target_id: String,
}

async fn handle_history_compare(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let Ok(req) = serde_json::from_slice::<CompareRequest>(&body) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Both 'base_id' and 'target_id' are required",
        );
    };
    if req.base_id.is_empty() || req.target_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Both 'base_id' and 'target_id' are required",
        );
    }

    let db = Arc::clone(&state.db);
    match tokio::task::spawn_blocking(move || db.compare_snapshots(&req.base_id, &req.target_id))
        .await
    {
        Ok(Ok(diff)) => axum::Json(diff).into_response(),
        Ok(Err(DbError::NotFound(msg))) => api_error(StatusCode::NOT_FOUND, msg),
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PruneRequest {
    retention_days: Option<i32>,
    max_snapshots: Option<i32>,
}

async fn handle_history_prune(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let req: PruneRequest = serde_json::from_slice(&body).unwrap_or_default();
    let db = Arc::clone(&state.db);
    match tokio::task::spawn_blocking(move || {
        let settings = db.get_settings()?;
        let days = req.retention_days.unwrap_or(settings.retention_days);
        let count = req.max_snapshots.unwrap_or(settings.max_snapshots);
        db.prune_retention(days, count)
    })
    .await
    {
        Ok(Ok(deleted)) => {
            if deleted > 0 {
                media::invalidate_allowed_media_roots(&state);
            }
            axum::Json(json!({
                "success": true,
                "deleted": deleted,
            }))
            .into_response()
        }
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_schedules_list(State(state): State<Arc<AppState>>) -> Response {
    let db = Arc::clone(&state.db);
    match tokio::task::spawn_blocking(move || db.list_schedules()).await {
        Ok(Ok(schedules)) => axum::Json(json!({
            "success": true,
            "schedules": schedules,
        }))
        .into_response(),
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_schedules_save(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    save_schedule_inner(state, None, body).await
}

async fn handle_schedules_update(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    save_schedule_inner(state, Some(id), body).await
}

fn default_schedule_frequency() -> String {
    "daily".to_string()
}

fn default_schedule_hour() -> i32 {
    3
}

#[derive(Deserialize)]
struct SaveScheduleRequest {
    #[serde(default)]
    id: String,
    path: String,
    #[serde(default = "default_schedule_frequency")]
    frequency: String,
    #[serde(default = "default_schedule_hour")]
    hour: i32,
    #[serde(default)]
    minute: i32,
    #[serde(default)]
    weekday: i32,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    auto_dedupe_mode: Option<DedupeMode>,
    #[serde(default)]
    dedupe_alert_gb: Option<f64>,
}

async fn save_schedule_inner(
    state: Arc<AppState>,
    path_id: Option<String>,
    body: Bytes,
) -> Response {
    if body.len() > MAX_BODY_LIMIT {
        return api_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let Ok(req) = serde_json::from_slice::<SaveScheduleRequest>(&body) else {
        return api_error(StatusCode::BAD_REQUEST, "Invalid schedule payload");
    };
    let alert_gb = match req.dedupe_alert_gb {
        Some(v) if !v.is_finite() => {
            return api_error(StatusCode::BAD_REQUEST, "dedupe_alert_gb must be finite");
        }
        Some(v) => v.max(0.0),
        None => 0.0,
    };

    let sched_id = match path_id {
        Some(id) if !id.is_empty() => id,
        _ => req.id,
    };

    let trimmed = req.path.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_absolute() {
        return api_error(StatusCode::BAD_REQUEST, "Schedule path must be absolute");
    }
    if let Err((status, msg)) =
        validate_scan_root_containment(Path::new(trimmed), &state.base_scan_roots, true)
    {
        return api_error(status, msg);
    }
    let clean = lexical_clean(Path::new(trimmed));
    match std::fs::metadata(&clean) {
        Ok(meta) if meta.is_dir() => {}
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("Directory does not exist: {}", clean.display()),
            );
        }
    }

    let frequency = if matches!(req.frequency.as_str(), "hourly" | "daily" | "weekly") {
        req.frequency
    } else {
        "daily".to_string()
    };
    let hour = if (0..=23).contains(&req.hour) {
        req.hour
    } else {
        3
    };
    let minute = if (0..=59).contains(&req.minute) {
        req.minute
    } else {
        0
    };
    let weekday = if (0..=6).contains(&req.weekday) {
        req.weekday
    } else {
        0
    };

    let mut sched = ScanSchedule {
        id: sched_id,
        path: clean.to_string_lossy().into_owned(),
        frequency,
        hour,
        minute,
        weekday,
        enabled: req.enabled,
        auto_dedupe_mode: req.auto_dedupe_mode,
        dedupe_alert_gb: alert_gb,
        ..Default::default()
    };
    sched.next_run_at = if sched.enabled {
        Some(compute_next_run(&sched, Local::now()).to_rfc3339())
    } else {
        None
    };

    let db = Arc::clone(&state.db);
    match tokio::task::spawn_blocking(move || {
        if !sched.id.is_empty()
            && let Ok(existing) = db.get_schedule(&sched.id)
        {
            sched.created_at = existing.created_at;
            sched.last_run_at = existing.last_run_at;
            sched.last_status = existing.last_status;
            sched.last_error = existing.last_error;
            sched.last_dedupe_groups = existing.last_dedupe_groups;
            sched.last_dedupe_reclaimable_bytes = existing.last_dedupe_reclaimable_bytes;
            sched.last_dedupe_at = existing.last_dedupe_at;
            sched.last_dedupe_note = existing.last_dedupe_note;
        }
        db.save_schedule(&mut sched)?;
        Ok::<ScanSchedule, DbError>(sched)
    })
    .await
    {
        Ok(Ok(saved)) => {
            media::invalidate_allowed_media_roots(&state);
            axum::Json(json!({
                "success": true,
                "schedule": saved,
            }))
            .into_response()
        }
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_schedules_delete(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if id.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "Invalid schedule ID");
    }
    let db = Arc::clone(&state.db);
    match tokio::task::spawn_blocking(move || db.delete_schedule(&id)).await {
        Ok(Ok(())) => {
            media::invalidate_allowed_media_roots(&state);
            axum::Json(json!({
                "success": true,
                "message": "Schedule deleted",
            }))
            .into_response()
        }
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_schedules_run(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if id.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "Invalid schedule ID");
    }
    if state.scanner.is_active() {
        return api_error(StatusCode::CONFLICT, "A scan is already in progress");
    }
    match state.scheduler.trigger_now(&id).await {
        Ok(()) => axum::Json(json!({
            "success": true,
            "message": "Scheduled scan triggered",
        }))
        .into_response(),
        Err(e) => api_error(StatusCode::NOT_FOUND, e),
    }
}

async fn handle_settings_get(State(state): State<Arc<AppState>>) -> Response {
    let db = Arc::clone(&state.db);
    match tokio::task::spawn_blocking(move || db.get_settings()).await {
        Ok(Ok(settings)) => axum::Json(settings).into_response(),
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_settings_save(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    let Ok(mut incoming) = serde_json::from_slice::<AppSettings>(&body) else {
        return api_error(StatusCode::BAD_REQUEST, "Invalid settings payload");
    };
    if incoming.min_rect_size < 1 {
        incoming.min_rect_size = 1;
    }
    if incoming.theme != "dark" && incoming.theme != "light" {
        incoming.theme = "dark".to_string();
    }
    if incoming.treemap_shading != "cushion" && incoming.treemap_shading != "flat" {
        incoming.treemap_shading = "cushion".to_string();
    }
    if !matches!(
        incoming.treemap_color_by.as_str(),
        "extension" | "folder" | "depth" | "class"
    ) {
        incoming.treemap_color_by = "extension".to_string();
    }

    let mut clean_excludes = Vec::with_capacity(incoming.exclude_patterns.len());
    let mut seen = HashSet::new();
    for raw in incoming.exclude_patterns {
        let p = raw.trim().to_string();
        if p.is_empty() || !seen.insert(p.clone()) {
            continue;
        }
        clean_excludes.push(p);
        if clean_excludes.len() >= 100 {
            break;
        }
    }
    incoming.exclude_patterns = clean_excludes;

    match alerts::validate_webhook_url(&incoming.alerts.webhook_url) {
        Ok(clean) => incoming.alerts.webhook_url = clean,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e),
    }
    incoming.alerts.volume_percent_threshold =
        incoming.alerts.volume_percent_threshold.clamp(0, 100);
    if incoming.alerts.growth_gb_threshold < 0 {
        incoming.alerts.growth_gb_threshold = 0;
    }

    let db = Arc::clone(&state.db);
    let to_save = incoming.clone();
    match tokio::task::spawn_blocking(move || db.save_settings(&to_save)).await {
        Ok(Ok(())) => axum::Json(json!({
            "success": true,
            "settings": incoming,
        }))
        .into_response(),
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct AlertsTestRequest {
    webhook_url: String,
}

async fn handle_alerts_test(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if body.len() > MAX_BODY_LIMIT {
        return api_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let req: AlertsTestRequest = serde_json::from_slice(&body).unwrap_or_default();
    let mut target = req.webhook_url.trim().to_string();
    if target.is_empty() {
        let db = Arc::clone(&state.db);
        target = tokio::task::spawn_blocking(move || db.get_settings())
            .await
            .ok()
            .and_then(Result::ok)
            .map(|s| s.alerts.webhook_url)
            .unwrap_or_default();
    }

    match alerts::send_test_with_local_policy(&target, state.allow_local_webhooks).await {
        Ok(()) => axum::Json(json!({
            "success": true,
            "message": "Test notification delivered",
        }))
        .into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ExportQuery {
    id: String,
    format: String,
}

async fn handle_export(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ExportQuery>,
) -> Response {
    let format = if q.format.is_empty() {
        "json".to_string()
    } else {
        q.format.to_ascii_lowercase()
    };

    let snapshot = if !q.id.is_empty() {
        load_snapshot_by_id(&state, &q.id).await
    } else {
        load_latest_snapshot(&state).await
    };

    let Some(snapshot) = snapshot else {
        return api_error(StatusCode::NOT_FOUND, "Snapshot not found for export");
    };

    let raw_base = Path::new(&snapshot.root_path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".to_string());
    let mut base_name = sanitize_filename_component(&raw_base);
    if base_name.is_empty() || base_name == "_" {
        base_name = "root".to_string();
    }
    let filename = format!("syndirstat_{base_name}_{}", now_unix_secs());

    if format == "csv" {
        let mut extra_headers = Vec::new();
        if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}.csv\"")) {
            extra_headers.push((header::CONTENT_DISPOSITION, cd));
        }
        return stream_blocking_writer("text/csv; charset=utf-8", extra_headers, move |writer| {
            write_csv_export(writer, &snapshot)
        });
    }

    let mut extra_headers = Vec::new();
    if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}.json\"")) {
        extra_headers.push((header::CONTENT_DISPOSITION, cd));
    }
    stream_blocking_writer(
        "application/json; charset=utf-8",
        extra_headers,
        move |writer| write_snapshot_json(writer, &snapshot, 0, true),
    )
}

fn sanitize_filename_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_underscore = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    out
}

fn write_csv_export<W: std::io::Write>(out: &mut W, snap: &ScanSnapshot) -> std::io::Result<()> {
    out.write_all(b"Path,Name,Type,Size_Bytes,Allocated_Bytes,Files,Folders,Modified\n")?;
    if snap.tree.is_empty() {
        return Ok(());
    }

    let mut stack = vec![(snap.tree.root_id(), snap.root_path.clone())];
    while let Some((id, path)) = stack.pop() {
        let node = snap.tree.node(id);
        let name = snap.tree.name_lossy(id);
        let node_type = if node.is_dir() {
            "Directory".to_string()
        } else {
            snap.tree.ext(id)
        };
        let counts = snap.tree.dir_counts(id);
        let modified = unix_to_rfc3339(node.mtime);

        write_csv_field(out, &path)?;
        out.write_all(b",")?;
        write_csv_field(out, &name)?;
        out.write_all(b",")?;
        write_csv_field(out, &node_type)?;
        write!(
            out,
            ",{},{},{},{},",
            node.size, node.allocated, counts.files, counts.dirs
        )?;
        write_csv_field(out, &modified)?;
        out.write_all(b"\n")?;

        let children = snap.tree.children(id);
        for &cid in children.iter().rev() {
            let child_name = snap.tree.name_lossy(cid);
            let child_path = if path == "/" {
                format!("/{child_name}")
            } else if path.ends_with('/') {
                format!("{path}{child_name}")
            } else {
                format!("{path}/{child_name}")
            };
            stack.push((cid, child_path));
        }
    }
    Ok(())
}

fn write_csv_field<W: std::io::Write>(out: &mut W, field: &str) -> std::io::Result<()> {
    let needs_formula_prefix = field
        .as_bytes()
        .first()
        .is_some_and(|b| matches!(b, b'=' | b'+' | b'-' | b'@' | b'\t' | b'\r'));
    if needs_formula_prefix || field.contains([',', '"', '\n', '\r']) {
        out.write_all(b"\"")?;
        if needs_formula_prefix {
            out.write_all(b"'")?;
        }
        for b in field.bytes() {
            if b == b'"' {
                out.write_all(b"\"\"")?;
            } else {
                out.write_all(&[b])?;
            }
        }
        out.write_all(b"\"")?;
    } else {
        out.write_all(field.as_bytes())?;
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct BloatQuery {
    snapshot_id: Option<String>,
}

async fn handle_bloat(State(state): State<Arc<AppState>>, Query(q): Query<BloatQuery>) -> Response {
    let snapshot = if let Some(ref id) = q.snapshot_id
        && !id.is_empty()
    {
        load_snapshot_by_id(&state, id).await
    } else {
        load_latest_snapshot(&state).await
    };

    let Some(snap) = snapshot else {
        return api_error(
            StatusCode::NOT_FOUND,
            "No scan snapshot available for bloat report",
        );
    };

    let root_path_for_pools = snap.root_path.clone();
    let pools = tokio::task::spawn_blocking(move || collect_pools(&root_path_for_pools))
        .await
        .unwrap_or_default();

    axum::Json(json!({
        "snapshot_id": snap.id,
        "root_path": snap.root_path,
        "created_at": snap.created_at,
        "bloat_report": snap.bloat_report,
        "pools": pools,
    }))
    .into_response()
}

fn collect_pools(root_path: &str) -> Vec<PoolInfo> {
    let mut pools = Vec::new();
    let mut seen_ids = HashSet::new();

    let mut push_path = |p: &Path| {
        #[cfg(unix)]
        let dev = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(p).map(|m| m.dev()).unwrap_or(0)
        };
        #[cfg(not(unix))]
        let dev = 0u64;

        let pool = RealPlatform.pool_for_dev(dev, p);
        if seen_ids.insert(pool.id) {
            pools.push(pool);
        }
    };

    push_path(Path::new(root_path));
    for vol in discover_volumes(&RealPlatform) {
        push_path(Path::new(&vol.mount_path));
    }
    pools
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DuplicatesRequest {
    #[serde(alias = "scan_id")]
    snapshot_id: Option<String>,
    #[serde(alias = "path")]
    scope_path: Option<String>,
    #[serde(alias = "min_size_bytes")]
    min_size: Option<u64>,
    hash_algo: Option<HashAlgo>,
    ignore_eadir: Option<bool>,
    include_recycle: Option<bool>,
    detect_shared_extents: Option<bool>,
    xattr_cache: Option<bool>,
    keep_policy: Option<KeepPolicy>,
    mode: DedupeMode,
    image_params: Option<ImageDedupeParams>,
    video_params: Option<VideoDedupeParams>,
    archive_params: Option<ArchiveDedupeParams>,
}

async fn handle_duplicates(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if body.len() > MAX_BODY_LIMIT {
        return api_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let req: DuplicatesRequest = if body.is_empty() {
        DuplicatesRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => return api_error(StatusCode::BAD_REQUEST, format!("Invalid request: {e}")),
        }
    };

    let snapshot = if let Some(ref id) = req.snapshot_id
        && !id.is_empty()
    {
        load_snapshot_by_id(&state, id).await
    } else {
        load_latest_snapshot(&state).await
    };

    let Some(snap) = snapshot else {
        return api_error(
            StatusCode::NOT_FOUND,
            "No scan snapshot available for duplicate analysis",
        );
    };

    if state
        .dedupe_active
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return api_error(
            StatusCode::CONFLICT,
            "A duplicate scan is already in progress",
        );
    }

    let _active_guard = DedupeActiveGuard(Arc::clone(&state.dedupe_active));
    state.dedupe_cancel.store(false, Ordering::Release);

    let policy = req.keep_policy.clone().unwrap_or_default();
    let tier_params = build_manual_dedupe_params(req);

    let res = run_dedupe_task(
        Arc::clone(&state.db),
        Arc::clone(&state.dedupe_cancel),
        Arc::clone(&state.dedupe_progress),
        state.dedupe_tx.clone(),
        Arc::clone(&state.latest_dedupe),
        Arc::clone(&state.allowed_media_roots),
        snap,
        tier_params,
        policy,
    )
    .await;

    match res {
        Ok(report) => axum::Json(report).into_response(),
        Err((status, err)) => api_error(status, err),
    }
}

struct DedupeActiveGuard(Arc<AtomicBool>);
impl Drop for DedupeActiveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

enum DedupeTierParams {
    Exact(ExactDedupeParams),
    Image(ImageDedupeParams),
    Video(VideoDedupeParams),
    Archive(ArchiveDedupeParams),
}

fn build_manual_dedupe_params(req: DuplicatesRequest) -> DedupeTierParams {
    match req.mode {
        DedupeMode::Exact => {
            let defaults = ExactDedupeParams::default();
            DedupeTierParams::Exact(ExactDedupeParams {
                scope_path: req.scope_path,
                min_size: req.min_size.unwrap_or(defaults.min_size),
                hash_algo: req.hash_algo.unwrap_or(defaults.hash_algo),
                ignore_eadir: req.ignore_eadir.unwrap_or(defaults.ignore_eadir),
                include_recycle: req.include_recycle.unwrap_or(defaults.include_recycle),
                detect_shared_extents: req
                    .detect_shared_extents
                    .unwrap_or(defaults.detect_shared_extents),
                xattr_cache: req.xattr_cache.unwrap_or(defaults.xattr_cache),
            })
        }
        DedupeMode::Image => {
            let had_sub = req.image_params.is_some();
            let mut params = req.image_params.unwrap_or_default();
            if params.scope_path.is_none() {
                params.scope_path = req.scope_path;
            }
            if !had_sub {
                if let Some(ms) = req.min_size {
                    params.min_size = ms;
                }
                if let Some(ig) = req.ignore_eadir {
                    params.ignore_eadir = ig;
                }
                if let Some(ir) = req.include_recycle {
                    params.include_recycle = ir;
                }
            } else if params.min_size == 0
                && let Some(ms) = req.min_size
            {
                params.min_size = ms;
            }
            DedupeTierParams::Image(params)
        }
        DedupeMode::Video => {
            let had_sub = req.video_params.is_some();
            let mut params = req.video_params.unwrap_or_default();
            if params.scope_path.is_none() {
                params.scope_path = req.scope_path;
            }
            if !had_sub {
                if let Some(ms) = req.min_size {
                    params.min_size = ms;
                }
                if let Some(ig) = req.ignore_eadir {
                    params.ignore_eadir = ig;
                }
                if let Some(ir) = req.include_recycle {
                    params.include_recycle = ir;
                }
            } else if params.min_size == 0
                && let Some(ms) = req.min_size
            {
                params.min_size = ms;
            }
            DedupeTierParams::Video(params)
        }
        DedupeMode::Archive => {
            let had_sub = req.archive_params.is_some();
            let mut params = req.archive_params.unwrap_or_default();
            if params.scope_path.is_none() {
                params.scope_path = req.scope_path;
            }
            if !had_sub {
                if let Some(ms) = req.min_size {
                    params.min_size = ms;
                }
                if let Some(ig) = req.ignore_eadir {
                    params.ignore_eadir = ig;
                }
                if let Some(ir) = req.include_recycle {
                    params.include_recycle = ir;
                }
            } else if params.min_size == ArchiveDedupeParams::default().min_size
                && let Some(ms) = req.min_size
            {
                params.min_size = ms;
            }
            DedupeTierParams::Archive(params)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_dedupe_task(
    db: Arc<Database>,
    cancel: Arc<AtomicBool>,
    dedupe_progress: Arc<Mutex<DedupeProgress>>,
    dedupe_tx: broadcast::Sender<DedupeProgress>,
    latest_dedupe: Arc<Mutex<Option<DuplicateReport>>>,
    allowed_media_roots: Arc<RwLock<media::AllowedMediaRootsCache>>,
    snap: ScanSnapshot,
    tier_params: DedupeTierParams,
    policy: KeepPolicy,
) -> Result<DuplicateReport, (StatusCode, String)> {
    let progress_for_task = Arc::clone(&dedupe_progress);
    let tx_for_task = dedupe_tx.clone();
    let res = tokio::task::spawn_blocking(move || {
        let on_progress = |prog: DedupeProgress| {
            *progress_for_task
                .lock()
                .expect("dedupe progress lock poisoned") = prog.clone();
            let _ = tx_for_task.send(prog);
        };
        let mut report = match tier_params {
            DedupeTierParams::Exact(params) => find_exact_duplicates(
                &cancel,
                &snap,
                &params,
                Some(&db),
                &RealPlatform,
                on_progress,
            ),
            DedupeTierParams::Image(params) => find_image_duplicates(
                &cancel,
                &snap,
                &params,
                Some(&db),
                &RealPlatform,
                on_progress,
            ),
            DedupeTierParams::Video(params) => find_video_duplicates(
                &cancel,
                &snap,
                &params,
                Some(&db),
                &RealPlatform,
                on_progress,
            ),
            DedupeTierParams::Archive(params) => find_archive_duplicates(
                &cancel,
                &snap,
                &params,
                Some(&db),
                &RealPlatform,
                on_progress,
            ),
        }?;
        apply_keep_policy(&mut report, &policy);
        Ok::<DuplicateReport, String>(report)
    })
    .await;

    let report = match res {
        Ok(Ok(r)) => r,
        Ok(Err(err)) => {
            let err_prog = DedupeProgress {
                stage: "error".to_string(),
                active: false,
                error: err.clone(),
                ..Default::default()
            };
            *dedupe_progress
                .lock()
                .expect("dedupe progress lock poisoned") = err_prog.clone();
            let _ = dedupe_tx.send(err_prog);
            return Err((StatusCode::INTERNAL_SERVER_ERROR, err));
        }
        Err(err) => return Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string())),
    };

    *latest_dedupe.lock().expect("latest dedupe lock poisoned") = Some(report.clone());
    media::invalidate_allowed_media_roots_cache(&allowed_media_roots);
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
async fn run_scheduled_dedupe(
    db: Arc<Database>,
    allowed_media_roots: Arc<RwLock<media::AllowedMediaRootsCache>>,
    dedupe_active: Arc<AtomicBool>,
    dedupe_cancel: Arc<AtomicBool>,
    dedupe_progress: Arc<Mutex<DedupeProgress>>,
    dedupe_tx: broadcast::Sender<DedupeProgress>,
    latest_dedupe: Arc<Mutex<Option<DuplicateReport>>>,
    snapshot: ScanSnapshot,
    mode: DedupeMode,
    dedupe_alert_gb: f64,
    allow_local_webhooks: bool,
) -> ScheduledRunOutcome {
    if dedupe_active
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return ScheduledRunOutcome {
            dedupe_groups: None,
            dedupe_reclaimable_bytes: None,
            dedupe_at: None,
            dedupe_note: "Skipped: manual dedupe active".to_string(),
        };
    }

    let _active_guard = DedupeActiveGuard(dedupe_active);
    dedupe_cancel.store(false, Ordering::Release);

    let tier_params = match mode {
        DedupeMode::Exact => DedupeTierParams::Exact(ExactDedupeParams::default()),
        DedupeMode::Image => DedupeTierParams::Image(ImageDedupeParams {
            min_size: 64 * 1024,
            ..Default::default()
        }),
        DedupeMode::Video => DedupeTierParams::Video(VideoDedupeParams {
            min_size: 1024 * 1024,
            ..Default::default()
        }),
        DedupeMode::Archive => DedupeTierParams::Archive(ArchiveDedupeParams::default()),
    };

    let root_path = snapshot.root_path.clone();
    let bloat_total_bytes = snapshot
        .bloat_report
        .entries
        .iter()
        .fold(0u64, |acc, entry| acc.saturating_add(entry.allocated_bytes));

    let report = match run_dedupe_task(
        Arc::clone(&db),
        dedupe_cancel,
        dedupe_progress,
        dedupe_tx,
        latest_dedupe,
        allowed_media_roots,
        snapshot,
        tier_params,
        KeepPolicy::default(),
    )
    .await
    {
        Ok(r) => r,
        Err((_, err)) => {
            return ScheduledRunOutcome {
                dedupe_groups: None,
                dedupe_reclaimable_bytes: None,
                dedupe_at: None,
                dedupe_note: err,
            };
        }
    };

    let settings = {
        let db_c = Arc::clone(&db);
        tokio::task::spawn_blocking(move || db_c.get_settings())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    };
    let webhook_url = settings.alerts.webhook_url.trim().to_string();
    if !webhook_url.is_empty() && dedupe_alert_gb.is_finite() && dedupe_alert_gb > 0.0 {
        let threshold_bytes_f64 = dedupe_alert_gb * 1_073_741_824.0;
        let threshold_bytes = if threshold_bytes_f64 >= u64::MAX as f64 {
            u64::MAX
        } else {
            threshold_bytes_f64.max(0.0) as u64
        };
        if report.physical_reclaimable_bytes > 0
            && report.physical_reclaimable_bytes >= threshold_bytes
            && let Err(err) = alerts::send_dedupe_digest_with_local_policy(
                &webhook_url,
                &root_path,
                mode,
                report.groups_count,
                report.physical_reclaimable_bytes,
                bloat_total_bytes,
                allow_local_webhooks,
            )
            .await
        {
            eprintln!("[Alerts] Scheduled dedupe digest delivery failed for {root_path}: {err}");
        }
    }

    ScheduledRunOutcome {
        dedupe_groups: Some(report.groups_count as u64),
        dedupe_reclaimable_bytes: Some(report.physical_reclaimable_bytes),
        dedupe_at: Some(now_rfc3339()),
        dedupe_note: report.warnings.join("; "),
    }
}

async fn handle_duplicates_events(
    State(state): State<Arc<AppState>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let current = state
        .dedupe_progress
        .lock()
        .expect("dedupe progress lock poisoned")
        .clone();
    let rx = state.dedupe_tx.subscribe();

    let initial = stream::once(async move { Ok(sse_json_event(&current)) });
    let updates = BroadcastStream::new(rx).filter_map(|item| match item {
        Ok(progress) => Some(Ok(sse_json_event(&progress))),
        Err(_) => None,
    });

    Sse::new(initial.chain(updates)).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(25))
            .text("keepalive"),
    )
}

async fn handle_duplicates_cancel(State(state): State<Arc<AppState>>) -> Response {
    state.dedupe_cancel.store(true, Ordering::Release);
    axum::Json(json!({
        "success": true,
        "message": "Duplicate scan cancellation requested",
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RankRequest {
    Wrapped { policy: KeepPolicy },
    Direct(KeepPolicy),
}

async fn handle_duplicates_rank(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if body.len() > MAX_BODY_LIMIT {
        return api_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let policy = if body.is_empty() {
        KeepPolicy::default()
    } else {
        match serde_json::from_slice::<RankRequest>(&body) {
            Ok(RankRequest::Wrapped { policy }) | Ok(RankRequest::Direct(policy)) => policy,
            Err(e) => {
                return api_error(StatusCode::BAD_REQUEST, format!("Invalid keep policy: {e}"));
            }
        }
    };

    let Some(mut report) = state
        .latest_dedupe
        .lock()
        .expect("latest dedupe lock poisoned")
        .clone()
    else {
        return api_error(StatusCode::NOT_FOUND, "No duplicate report available yet");
    };

    let ranked = match tokio::task::spawn_blocking(move || {
        apply_keep_policy(&mut report, &policy);
        report
    })
    .await
    {
        Ok(r) => r,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    *state
        .latest_dedupe
        .lock()
        .expect("latest dedupe lock poisoned") = Some(ranked.clone());
    axum::Json(ranked).into_response()
}

fn validate_remediation_scan_roots(
    req: &RemediationRequest,
    base_scan_roots: &[PathBuf],
) -> Result<(), (StatusCode, String)> {
    if base_scan_roots.is_empty() {
        return Ok(());
    }
    if req.scan_root.trim().is_empty() {
        return Err((
            StatusCode::FORBIDDEN,
            "scan_root must be within allowed scan roots".to_string(),
        ));
    }
    validate_scan_root_containment(Path::new(req.scan_root.trim()), base_scan_roots, false)?;
    for op in &req.operations {
        let keeper_raw = op.keeper_path.trim();
        let keeper_disk = if Path::new(keeper_raw).exists() {
            keeper_raw
        } else if let Some((container, _)) = keeper_raw.split_once("::") {
            container.trim()
        } else {
            keeper_raw
        };
        validate_scan_root_containment(Path::new(keeper_disk), base_scan_roots, false)?;
        for target in &op.target_paths {
            validate_scan_root_containment(Path::new(target.trim()), base_scan_roots, false)?;
        }
    }
    Ok(())
}

async fn default_scan_root(state: &AppState) -> String {
    if let Some(snap) = load_latest_snapshot(state).await {
        return snap.root_path;
    }
    state
        .latest_dedupe
        .lock()
        .expect("latest dedupe lock poisoned")
        .as_ref()
        .map(|r| r.root_path.clone())
        .unwrap_or_default()
}

async fn handle_remediate_plan(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if body.len() > MAX_BODY_LIMIT {
        return api_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let Ok(mut req) = serde_json::from_slice::<RemediationRequest>(&body) else {
        return api_error(StatusCode::BAD_REQUEST, "Invalid remediation plan request");
    };
    req.dry_run = true;
    if req.scan_root.trim().is_empty() {
        req.scan_root = default_scan_root(&state).await;
    }
    if let Err((status, msg)) = validate_remediation_scan_roots(&req, &state.base_scan_roots) {
        return api_error(status, msg);
    }

    match tokio::task::spawn_blocking(move || plan_remediation(&req, &RealPlatform)).await {
        Ok(Ok(plan)) => axum::Json(plan).into_response(),
        Ok(Err(e)) => api_error(StatusCode::BAD_REQUEST, e),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn apply_remediation_outcome_to_report(
    report: &mut DuplicateReport,
    action: RemediationAction,
    outcome: &RemediationOutcome,
) {
    let succeeded_results: Vec<_> = outcome.results.iter().filter(|r| r.succeeded).collect();
    if succeeded_results.is_empty() {
        return;
    }

    let mut freed_by_group: HashMap<&str, u64> = HashMap::new();
    for r in &succeeded_results {
        *freed_by_group.entry(r.group_id.as_str()).or_insert(0) += r.physical_freed_bytes;
    }

    match action {
        RemediationAction::Recycle | RemediationAction::Delete | RemediationAction::Hardlink => {
            let succeeded_targets: HashSet<&str> = succeeded_results
                .iter()
                .map(|r| r.target_path.as_str())
                .collect();
            report.groups.retain_mut(|group| {
                group
                    .items
                    .retain(|item| !succeeded_targets.contains(item.path.as_str()));
                if group.items.len() < 2 {
                    return false;
                }
                if !group.items.iter().any(|i| i.is_keeper) {
                    group.items[0].is_keeper = true;
                }
                group.reclaimable_bytes =
                    if matches!(group.kind, DedupeGroupKind::Image | DedupeGroupKind::Video) {
                        if let Some(keeper) = group.items.iter().find(|i| i.is_keeper) {
                            group.size = keeper.size;
                        }
                        group
                            .items
                            .iter()
                            .filter(|i| !i.is_keeper)
                            .map(|i| i.size)
                            .fold(0u64, u64::saturating_add)
                    } else {
                        group
                            .size
                            .saturating_mul(group.items.len().saturating_sub(1) as u64)
                    };
                let freed = freed_by_group.get(group.id.as_str()).copied().unwrap_or(0);
                group.physical_reclaimable_bytes = if group.already_reflinked {
                    0
                } else {
                    group
                        .physical_reclaimable_bytes
                        .saturating_sub(freed)
                        .min(group.reclaimable_bytes)
                };
                true
            });
        }
        RemediationAction::Reflink => {
            for group in &mut report.groups {
                let group_keepers: HashSet<&str> = succeeded_results
                    .iter()
                    .filter(|r| r.group_id == group.id)
                    .map(|r| r.keeper_path.as_str())
                    .collect();
                let group_targets: HashSet<&str> = succeeded_results
                    .iter()
                    .filter(|r| r.group_id == group.id)
                    .map(|r| r.target_path.as_str())
                    .collect();
                if group_keepers.is_empty() && group_targets.is_empty() {
                    continue;
                }
                for item in &mut group.items {
                    if group_targets.contains(item.path.as_str())
                        || group_keepers.contains(item.path.as_str())
                    {
                        item.shared_extents = true;
                    }
                }
                if group.items.iter().all(|i| i.shared_extents) {
                    group.already_reflinked = true;
                    group.physical_reclaimable_bytes = 0;
                } else if !group.already_reflinked {
                    let freed = freed_by_group.get(group.id.as_str()).copied().unwrap_or(0);
                    group.physical_reclaimable_bytes =
                        group.physical_reclaimable_bytes.saturating_sub(freed);
                }
            }
        }
    }

    report.groups_count = report.groups.len();
    report.folder_groups_count = report
        .groups
        .iter()
        .filter(|g| g.kind == DedupeGroupKind::Folder)
        .count();
    report.file_groups_count = report
        .groups
        .iter()
        .filter(|g| g.kind != DedupeGroupKind::Folder)
        .count();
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
}

async fn handle_remediate_execute(State(state): State<Arc<AppState>>, body: Bytes) -> Response {
    if body.len() > MAX_BODY_LIMIT {
        return api_error(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large");
    }
    let Ok(mut req) = serde_json::from_slice::<RemediationRequest>(&body) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "Invalid remediation execute request",
        );
    };
    if req.scan_root.trim().is_empty() {
        req.scan_root = default_scan_root(&state).await;
    }
    if let Err((status, msg)) = validate_remediation_scan_roots(&req, &state.base_scan_roots) {
        return api_error(status, msg);
    }

    let action = req.action;
    let db = Arc::clone(&state.db);
    let outcome = tokio::task::spawn_blocking(move || {
        let outcome = execute_remediation(&req, &RealPlatform, Some(&db))?;
        if !outcome.dry_run {
            for item in &outcome.results {
                if item.succeeded {
                    let _ = db.invalidate_path_prefix(&item.target_path);
                    if let Some(ref dest) = item.dest_path {
                        let _ = db.invalidate_path_prefix(dest);
                    }
                }
            }
        }
        Ok::<_, String>(outcome)
    })
    .await;

    match outcome {
        Ok(Ok(out)) => {
            if !out.dry_run && out.succeeded > 0 {
                let mut guard = state
                    .latest_dedupe
                    .lock()
                    .expect("latest dedupe lock poisoned");
                if let Some(ref mut report) = *guard {
                    apply_remediation_outcome_to_report(report, action, &out);
                }
            }
            axum::Json(out).into_response()
        }
        Ok(Err(e)) => api_error(StatusCode::BAD_REQUEST, e),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct JournalQuery {
    limit: Option<usize>,
}

async fn handle_remediate_journal(
    State(state): State<Arc<AppState>>,
    Query(q): Query<JournalQuery>,
) -> Response {
    let limit = q.limit.filter(|&l| l > 0 && l <= 1000).unwrap_or(100);
    let db = Arc::clone(&state.db);
    match tokio::task::spawn_blocking(move || db.list_journal(limit)).await {
        Ok(Ok(entries)) => axum::Json(json!({ "entries": entries })).into_response(),
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_static_fallback(
    State(state): State<Arc<AppState>>,
    uri: axum::http::Uri,
) -> Response {
    let raw_path = uri.path();
    if raw_path.starts_with("/api/") || raw_path == "/api" {
        return handle_api_not_found().await;
    }

    let rel_path = sanitize_static_rel_path(raw_path);

    if let Some(ref web_dir) = state.web_dir {
        let Ok(canon_web_dir) = std::fs::canonicalize(web_dir) else {
            return (StatusCode::NOT_FOUND, "Not Found").into_response();
        };
        if let Some(ref rel) = rel_path
            && !rel.is_empty()
            && *rel != "index.html"
        {
            let disk_path = web_dir.join(rel);
            if std::fs::symlink_metadata(&disk_path).is_ok() {
                let Ok(canon_disk) = std::fs::canonicalize(&disk_path) else {
                    return (StatusCode::FORBIDDEN, "Forbidden").into_response();
                };
                if !canon_disk.starts_with(&canon_web_dir) {
                    return (StatusCode::FORBIDDEN, "Forbidden").into_response();
                }
                if canon_disk.is_file()
                    && let Ok(bytes) = tokio::fs::read(&canon_disk).await
                {
                    return static_asset_response(rel, bytes);
                }
            }
        }
        let index_path = web_dir.join("index.html");
        if let Ok(canon_index) = std::fs::canonicalize(&index_path)
            && canon_index.starts_with(&canon_web_dir)
            && canon_index.is_file()
            && let Ok(bytes) = tokio::fs::read(&canon_index).await
        {
            return html_index_response(bytes);
        }
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }

    if let Some(ref rel) = rel_path
        && !rel.is_empty()
        && *rel != "index.html"
        && let Some((_, bytes)) = embedded_web::EMBEDDED_ASSETS
            .iter()
            .find(|(name, _)| *name == rel.as_str())
    {
        return static_asset_response(rel, (*bytes).to_vec());
    }

    if let Some((_, bytes)) = embedded_web::EMBEDDED_ASSETS
        .iter()
        .find(|(name, _)| *name == "index.html")
    {
        return html_index_response((*bytes).to_vec());
    }

    (StatusCode::NOT_FOUND, "Web UI assets not bundled").into_response()
}

fn sanitize_static_rel_path(raw: &str) -> Option<String> {
    let mut parts = Vec::new();
    for comp in Path::new(raw.trim_start_matches('/')).components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts.join("/"))
}

fn static_asset_response(rel_path: &str, bytes: Vec<u8>) -> Response {
    let mime = mime_for_path(rel_path);
    let mut resp = (StatusCode::OK, bytes).into_response();
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    if rel_path.starts_with("assets/") {
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
    }
    resp
}

fn html_index_response(bytes: Vec<u8>) -> Response {
    let mut resp = (StatusCode::OK, bytes).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

fn mime_for_path(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode, header};
    use flate2::read::GzDecoder;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use syndirstat_core::db::Database;
    use syndirstat_core::platform::RealPlatform;
    use syndirstat_core::scanner::Scanner;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    use super::{AppState, apply_remediation_outcome_to_report, build_router};
    use syndirstat_core::models::{DedupeGroupKind, DuplicateReport, ScanOptions, ScanSnapshot};
    use syndirstat_core::remediate::{RemediationAction, RemediationOutcome};

    fn test_app() -> (TempDir, Arc<AppState>, Router) {
        let dir = TempDir::new().expect("create temp dir");
        let db_dir = dir.path().join("db");
        fs::create_dir_all(&db_dir).expect("create db dir");
        let db = Arc::new(Database::new_unchecked_for_test(&db_dir).expect("init db"));
        let scanner = Arc::new(Scanner::new(Arc::new(RealPlatform)));
        let state = AppState::new(db, scanner, env!("CARGO_PKG_VERSION"));
        let router = build_router(Arc::clone(&state));
        (dir, state, router)
    }

    async fn send(
        router: &Router,
        req: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let resp = router.clone().oneshot(req).await.expect("oneshot request");
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }

    async fn send_json(
        router: &Router,
        method: Method,
        uri: &str,
        body: Option<Value>,
        cookie: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost:8742");
        if let Some(c) = cookie {
            builder = builder.header(header::COOKIE, c);
        }
        let req = if let Some(val) = body {
            builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(val.to_string()))
                .expect("build request")
        } else {
            builder.body(Body::empty()).expect("build request")
        };
        let (status, headers, bytes) = send(router, req).await;
        let parsed = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, parsed)
    }

    async fn wait_for_scan_done(router: &Router, cookie: Option<&str>, prev_id: Option<&str>) {
        for _ in 0..200 {
            let (status, _, body) =
                send_json(router, Method::GET, "/api/scan/status", None, cookie).await;
            if status == StatusCode::OK
                && body["active"] == false
                && body["has_result"] == true
                && prev_id.is_none_or(|p| body["snapshot_id"].as_str() != Some(p))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for scan completion");
    }

    #[tokio::test]
    async fn csrf_rejects_cross_origin_mutating_requests() {
        let (_dir, _state, router) = test_app();

        let req = Request::builder()
            .method(Method::POST)
            .uri("/api/scan")
            .header(header::HOST, "localhost:8742")
            .header(header::ORIGIN, "https://evil.example")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"path":"/tmp"}"#))
            .unwrap();
        let (status, _, _) = send(&router, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let req_ref = Request::builder()
            .method(Method::POST)
            .uri("/api/scan")
            .header(header::HOST, "localhost:8742")
            .header(header::REFERER, "https://evil.example/attack.html")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"path":"/tmp"}"#))
            .unwrap();
        let (status_ref, _, _) = send(&router, req_ref).await;
        assert_eq!(status_ref, StatusCode::FORBIDDEN);

        // Strict host:port matching rejects port mismatches by default.
        let req_port_mismatch = Request::builder()
            .method(Method::POST)
            .uri("/api/scan")
            .header(header::HOST, "localhost:8742")
            .header(header::ORIGIN, "http://localhost:5173")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"path":"relative/invalid"}"#))
            .unwrap();
        let (status_mismatch, _, _) = send(&router, req_port_mismatch).await;
        assert_eq!(status_mismatch, StatusCode::FORBIDDEN);

        // Exact host:port match passes CSRF and reaches handler validation.
        let req_same_origin = Request::builder()
            .method(Method::POST)
            .uri("/api/scan")
            .header(header::HOST, "localhost:8742")
            .header(header::ORIGIN, "http://localhost:8742")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"path":"relative/invalid"}"#))
            .unwrap();
        let (status_same, _, _) = send(&router, req_same_origin).await;
        assert_eq!(status_same, StatusCode::BAD_REQUEST);

        // Dev CORS opt-in allows port mismatch on same hostname.
        let mut dev_headers = axum::http::HeaderMap::new();
        dev_headers.insert(header::HOST, "localhost:8742".parse().unwrap());
        dev_headers.insert(header::ORIGIN, "http://localhost:5173".parse().unwrap());
        assert!(!super::same_origin_with_dev_cors(&dev_headers, false));
        assert!(super::same_origin_with_dev_cors(&dev_headers, true));

        // Sec-Fetch-Site: same-site is rejected; same-origin and none are accepted.
        let req_same_site = Request::builder()
            .method(Method::POST)
            .uri("/api/scan")
            .header(header::HOST, "localhost:8742")
            .header("sec-fetch-site", "same-site")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"path":"relative/invalid"}"#))
            .unwrap();
        let (status_same_site, _, _) = send(&router, req_same_site).await;
        assert_eq!(status_same_site, StatusCode::FORBIDDEN);

        let req_sf_same_origin = Request::builder()
            .method(Method::POST)
            .uri("/api/scan")
            .header(header::HOST, "localhost:8742")
            .header("sec-fetch-site", "same-origin")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"path":"relative/invalid"}"#))
            .unwrap();
        let (status_sf_ok, _, _) = send(&router, req_sf_same_origin).await;
        assert_eq!(status_sf_ok, StatusCode::BAD_REQUEST);

        let req_sf_none = Request::builder()
            .method(Method::POST)
            .uri("/api/scan")
            .header(header::HOST, "localhost:8742")
            .header("sec-fetch-site", "none")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"path":"relative/invalid"}"#))
            .unwrap();
        let (status_sf_none, _, _) = send(&router, req_sf_none).await;
        assert_eq!(status_sf_none, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn auth_flow_lock_login_and_unlock() {
        let (_dir, _state, router) = test_app();

        let (st, _, body) = send_json(&router, Method::GET, "/api/auth/status", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["enabled"], false);
        assert_eq!(body["authenticated"], true);

        let (st, headers, body) = send_json(
            &router,
            Method::POST,
            "/api/auth/password",
            Some(json!({ "current_password": "", "new_password": "secret123" })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["enabled"], true);
        let set_cookie = headers
            .get(header::SET_COOKIE)
            .expect("Set-Cookie header")
            .to_str()
            .unwrap()
            .to_string();
        assert!(set_cookie.contains("sds_session="));
        assert!(set_cookie.contains("HttpOnly"));

        let (st, _, body) = send_json(&router, Method::GET, "/api/volumes", None, None).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "auth_required");

        let (st, _, _) = send_json(&router, Method::GET, "/api/health", None, None).await;
        assert_eq!(st, StatusCode::OK);

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/auth/login",
            Some(json!({ "password": "wrong-password" })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let (st, headers, _) = send_json(
            &router,
            Method::POST,
            "/api/auth/login",
            Some(json!({ "password": "secret123" })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let cookie_header = headers
            .get(header::SET_COOKIE)
            .expect("login cookie")
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let (st, _, body) = send_json(
            &router,
            Method::GET,
            "/api/volumes",
            None,
            Some(&cookie_header),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(body["volumes"].is_array());

        let (st, _, body) = send_json(
            &router,
            Method::POST,
            "/api/auth/password",
            Some(json!({ "current_password": "secret123", "new_password": "" })),
            Some(&cookie_header),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["enabled"], false);

        let (st, _, _) = send_json(&router, Method::GET, "/api/volumes", None, None).await;
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn scan_etag_bloat_history_compare_and_gzip() {
        let (dir, _state, router) = test_app();
        let target = dir.path().join("nas_root");
        fs::create_dir_all(target.join("media")).unwrap();
        fs::create_dir_all(target.join("#recycle")).unwrap();
        fs::create_dir_all(target.join("@eaDir")).unwrap();
        fs::write(target.join("media/video.mkv"), vec![1u8; 4096]).unwrap();
        fs::write(target.join("#recycle/old.bin"), vec![2u8; 2048]).unwrap();
        fs::write(target.join("@eaDir/thumb.jpg"), vec![3u8; 512]).unwrap();

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": target })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        let (st, headers, latest1) =
            send_json(&router, Method::GET, "/api/scan/latest", None, None).await;
        assert_eq!(st, StatusCode::OK);
        let snap1_id = latest1["id"].as_str().unwrap().to_string();
        let etag = headers
            .get(header::ETAG)
            .expect("ETag header")
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(etag, format!("W/\"{snap1_id}-2000\""));

        let req_304 = Request::builder()
            .method(Method::GET)
            .uri("/api/scan/latest")
            .header(header::HOST, "localhost:8742")
            .header(header::IF_NONE_MATCH, etag.as_str())
            .body(Body::empty())
            .unwrap();
        let (st_304, _, _) = send(&router, req_304).await;
        assert_eq!(st_304, StatusCode::NOT_MODIFIED);

        let req_gz = Request::builder()
            .method(Method::GET)
            .uri("/api/scan/latest")
            .header(header::HOST, "localhost:8742")
            .header(header::ACCEPT_ENCODING, "gzip")
            .body(Body::empty())
            .unwrap();
        let (st_gz, hdr_gz, body_gz) = send(&router, req_gz).await;
        assert_eq!(st_gz, StatusCode::OK);
        assert_eq!(hdr_gz.get(header::CONTENT_ENCODING).unwrap(), "gzip");
        let mut decoded = String::new();
        GzDecoder::new(body_gz.as_slice())
            .read_to_string(&mut decoded)
            .expect("valid gzip payload");
        let decoded_json: Value = serde_json::from_str(&decoded).expect("valid json inside gzip");
        assert_eq!(decoded_json["id"], snap1_id);

        let (st, _, bloat) = send_json(&router, Method::GET, "/api/bloat", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(bloat["snapshot_id"], snap1_id);
        assert!(bloat["pools"].as_array().is_some_and(|p| !p.is_empty()));
        assert!(
            bloat["bloat_report"]["entries"]
                .as_array()
                .is_some_and(|e| !e.is_empty())
        );

        fs::write(target.join("media/new_file.dat"), vec![9u8; 8192]).unwrap();
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": target })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, Some(&snap1_id)).await;

        let (st, _, latest2) =
            send_json(&router, Method::GET, "/api/scan/latest", None, None).await;
        assert_eq!(st, StatusCode::OK);
        let snap2_id = latest2["id"].as_str().unwrap().to_string();
        assert_ne!(snap1_id, snap2_id);

        let (st, _, diff) = send_json(
            &router,
            Method::POST,
            "/api/history/compare",
            Some(json!({ "base_id": snap1_id, "target_id": snap2_id })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(diff["created_count"].as_u64().unwrap() >= 1);

        let req_csv = Request::builder()
            .method(Method::GET)
            .uri("/api/export?format=csv")
            .header(header::HOST, "localhost:8742")
            .body(Body::empty())
            .unwrap();
        let (st_csv, hdr_csv, body_csv) = send(&router, req_csv).await;
        assert_eq!(st_csv, StatusCode::OK);
        assert!(
            hdr_csv
                .get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/csv")
        );
        let csv_str = String::from_utf8(body_csv).unwrap();
        assert!(
            csv_str.starts_with("Path,Name,Type,Size_Bytes,Allocated_Bytes,Files,Folders,Modified")
        );
    }

    #[tokio::test]
    async fn milestone_1_dedupe_rank_remediate_and_journal_cycle() {
        let (dir, _state, router) = test_app();
        let root = dir.path().join("share");
        let dir_a = root.join("alpha");
        let dir_b = root.join("beta");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let payload = vec![0x5Au8; 70 * 1024];
        let file_a = dir_a.join("dup.bin");
        let file_b = dir_b.join("dup.bin");
        fs::write(&file_a, &payload).unwrap();
        fs::write(&file_b, &payload).unwrap();
        // Distinct sibling files keep alpha/beta from collapsing into a whole-folder duplicate group.
        fs::write(dir_a.join("unique_a.txt"), b"only in alpha").unwrap();
        fs::write(dir_b.join("unique_b.txt"), b"only in beta").unwrap();

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        let (st, _, report) = send_json(
            &router,
            Method::POST,
            "/api/duplicates",
            Some(json!({ "min_size": 1024 })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(report["groups_count"], 1);

        let (st, _, ranked) = send_json(
            &router,
            Method::POST,
            "/api/duplicates/rank",
            Some(json!({ "preferred_roots": [dir_b.to_string_lossy()] })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let group = &ranked["groups"][0];
        let group_id = group["id"].as_str().unwrap().to_string();
        let items = group["items"].as_array().unwrap();
        let keeper = items
            .iter()
            .find(|it| it["is_keeper"] == true)
            .expect("keeper item");
        assert_eq!(keeper["path"], file_b.to_string_lossy().as_ref());

        let (st, _, plan) = send_json(
            &router,
            Method::POST,
            "/api/remediate/plan",
            Some(json!({
                "action": "recycle",
                "create_recycle_if_missing": true,
                "scan_root": root,
                "operations": [{
                    "group_id": group_id,
                    "keeper_path": file_b,
                    "target_paths": [file_a]
                }]
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(plan["eligible_count"], 1);

        let (st, _, dry_outcome) = send_json(
            &router,
            Method::POST,
            "/api/remediate/execute",
            Some(json!({
                "action": "recycle",
                "dry_run": true,
                "create_recycle_if_missing": true,
                "scan_root": root,
                "operations": [{
                    "group_id": group_id,
                    "keeper_path": file_b,
                    "target_paths": [file_a]
                }]
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(dry_outcome["dry_run"], true);
        assert!(file_a.exists(), "dry_run must not move target file");

        let (st, _, real_outcome) = send_json(
            &router,
            Method::POST,
            "/api/remediate/execute",
            Some(json!({
                "action": "recycle",
                "dry_run": false,
                "create_recycle_if_missing": true,
                "scan_root": root,
                "operations": [{
                    "group_id": group_id,
                    "keeper_path": file_b,
                    "target_paths": [file_a]
                }]
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(real_outcome["dry_run"], false);
        assert_eq!(real_outcome["succeeded"], 1);
        assert!(
            !file_a.exists(),
            "recycled target should be moved to #recycle"
        );
        assert!(file_b.exists(), "keeper must remain untouched");

        let (st, _, journal) =
            send_json(&router, Method::GET, "/api/remediate/journal", None, None).await;
        assert_eq!(st, StatusCode::OK);
        let entries = journal["entries"].as_array().unwrap();
        assert!(entries.len() >= 2);

        // Re-ranking after live recycle must NOT resurrect the recycled target.
        let (st, _, ranked_after) = send_json(
            &router,
            Method::POST,
            "/api/duplicates/rank",
            Some(json!({ "preferred_roots": [dir_b.to_string_lossy()] })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(ranked_after["groups_count"], 0);
        assert!(ranked_after["groups"].as_array().unwrap().is_empty());
        assert_eq!(ranked_after["reclaimable_bytes"], 0);
        assert_eq!(ranked_after["duplicate_files_count"], 0);
    }

    #[tokio::test]
    async fn explicit_snapshot_id_prefers_in_memory_latest_result_over_sqlite() {
        use syndirstat_core::models::BloatReport;
        use syndirstat_core::tree::ScanTree;

        let (dir, state, router) = test_app();
        let root = dir.path().join("inmem_root");
        fs::create_dir_all(&root).unwrap();
        let payload = vec![0x3Cu8; 70 * 1024];
        fs::write(root.join("a.bin"), &payload).unwrap();
        fs::write(root.join("b.bin"), &payload).unwrap();

        let snap = state
            .scanner
            .scan_path(&root, ScanOptions::default())
            .unwrap();
        let snap_id = snap.id.clone();

        // Save an empty-tree stub under the SAME snapshot ID in SQLite while keeping the full
        // lossless ScanTree in `state.scanner.latest_result()`.
        let sqlite_stub = ScanSnapshot {
            id: snap_id.clone(),
            created_at: snap.created_at.clone(),
            volume_path: snap.volume_path.clone(),
            root_path: snap.root_path.clone(),
            total_bytes: 0,
            total_allocated: 0,
            total_files: 0,
            total_dirs: 0,
            duration_secs: 0.0,
            recycle_bytes: 0,
            syno_meta_bytes: 0,
            hardlink_saved_bytes: 0,
            inaccessible_dirs: 0,
            access_errors: Vec::new(),
            extensions: Vec::new(),
            volume_info: None,
            btrfs_info: None,
            bloat_report: BloatReport::default(),
            tree: Arc::new(ScanTree::default()),
        };
        state.db.save_snapshot(&sqlite_stub).unwrap();
        state.scanner.set_latest_result(snap);

        let (st, _, dedupe) = send_json(
            &router,
            Method::POST,
            "/api/duplicates",
            Some(json!({ "snapshot_id": snap_id, "min_size": 1024 })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            dedupe["groups_count"], 1,
            "handle_duplicates with explicit snapshot_id must use in-memory latest_result"
        );

        let (st, _, hist) = send_json(
            &router,
            Method::GET,
            &format!("/api/history/{snap_id}"),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(hist["total_files"], 2);

        let (st, _, bloat) = send_json(
            &router,
            Method::GET,
            &format!("/api/bloat?snapshot_id={snap_id}"),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(bloat["snapshot_id"], snap_id);

        let (st_csv, _, body_csv) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/export?id={snap_id}&format=csv"))
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_csv, StatusCode::OK);
        let csv_text = String::from_utf8(body_csv).unwrap();
        assert!(csv_text.contains("a.bin"));
        assert!(csv_text.contains("b.bin"));
    }

    #[test]
    fn apply_remediation_outcome_updates_hardlink_and_reflink_report_state() {
        use syndirstat_core::models::{DuplicateGroup, DuplicateItem};
        use syndirstat_core::remediate::ItemOutcome;

        let mk_item = |path: &str, is_keeper: bool| DuplicateItem {
            path: path.to_string(),
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            size: 1000,
            allocated: 1000,
            mtime: 100,
            dev: 1,
            ino: 1,
            shared_extents: false,
            in_recycle: false,
            is_keeper,
            locked_keeper: false,
            ..Default::default()
        };

        let mut report = DuplicateReport {
            groups_count: 1,
            file_groups_count: 1,
            duplicate_files_count: 2,
            reclaimable_bytes: 2000,
            physical_reclaimable_bytes: 2000,
            groups: vec![DuplicateGroup {
                id: "g1".to_string(),
                kind: DedupeGroupKind::File,
                hash: "h".to_string(),
                size: 1000,
                reclaimable_bytes: 2000,
                physical_reclaimable_bytes: 2000,
                already_reflinked: false,
                items: vec![
                    mk_item("/vol/k.bin", true),
                    mk_item("/vol/t1.bin", false),
                    mk_item("/vol/t2.bin", false),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };

        // Partial reflink: marks keeper + t1 shared, reduces physical_reclaimable_bytes to 1000.
        let partial_reflink = RemediationOutcome {
            dry_run: false,
            succeeded: 1,
            failed: 0,
            apparent_bytes: 1000,
            physical_freed_bytes: 1000,
            results: vec![ItemOutcome {
                group_id: "g1".to_string(),
                keeper_path: "/vol/k.bin".to_string(),
                target_path: "/vol/t1.bin".to_string(),
                dest_path: None,
                succeeded: true,
                skipped: false,
                apparent_bytes: 1000,
                physical_freed_bytes: 1000,
                error: None,
            }],
        };
        apply_remediation_outcome_to_report(
            &mut report,
            RemediationAction::Reflink,
            &partial_reflink,
        );
        assert!(!report.groups[0].already_reflinked);
        assert!(report.groups[0].items[0].shared_extents);
        assert!(report.groups[0].items[1].shared_extents);
        assert!(!report.groups[0].items[2].shared_extents);
        assert_eq!(report.physical_reclaimable_bytes, 1000);

        // Hardlink t2 into keeper: removes t2, leaves 2 items [k, t1] which are both shared -> 0 physical.
        let hardlink_t2 = RemediationOutcome {
            dry_run: false,
            succeeded: 1,
            failed: 0,
            apparent_bytes: 1000,
            physical_freed_bytes: 1000,
            results: vec![ItemOutcome {
                group_id: "g1".to_string(),
                keeper_path: "/vol/k.bin".to_string(),
                target_path: "/vol/t2.bin".to_string(),
                dest_path: None,
                succeeded: true,
                skipped: false,
                apparent_bytes: 1000,
                physical_freed_bytes: 1000,
                error: None,
            }],
        };
        apply_remediation_outcome_to_report(&mut report, RemediationAction::Hardlink, &hardlink_t2);
        assert_eq!(report.groups[0].items.len(), 2);
        assert_eq!(report.duplicate_files_count, 1);
        assert_eq!(report.reclaimable_bytes, 1000);
        assert_eq!(report.physical_reclaimable_bytes, 0);
    }

    #[tokio::test]
    async fn alerts_test_posts_slack_discord_json_to_mock_listener() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        fs::create_dir_all(&db_dir).unwrap();
        let db = Arc::new(Database::new_unchecked_for_test(&db_dir).unwrap());
        let scanner = Arc::new(Scanner::new(Arc::new(RealPlatform)));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let webhook_url = format!("http://{addr}/webhook");

        // Loopback webhook must be blocked by default.
        let default_state = AppState::with_options_and_config(
            Arc::clone(&db),
            Arc::clone(&scanner),
            None,
            None,
            Vec::new(),
            false,
            env!("CARGO_PKG_VERSION"),
        );
        let default_router = build_router(default_state);
        let (st_blocked, _, err_blocked) = send_json(
            &default_router,
            Method::POST,
            "/api/alerts/test",
            Some(json!({ "webhook_url": webhook_url })),
            None,
        )
        .await;
        assert_eq!(st_blocked, StatusCode::BAD_REQUEST);
        assert!(
            err_blocked["error"]
                .as_str()
                .is_some_and(|s| s.contains("blocked"))
        );

        let local_allowed_state = AppState::with_options_and_config(
            db,
            scanner,
            None,
            None,
            Vec::new(),
            true,
            env!("CARGO_PKG_VERSION"),
        );
        let router = build_router(local_allowed_state);

        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let mut total = 0usize;
            loop {
                let n = sock.read(&mut buf[total..]).await.unwrap();
                if n == 0 {
                    break;
                }
                total += n;
                if let Some(pos) = buf[..total].windows(4).position(|w| w == b"\r\n\r\n") {
                    let hdr = std::str::from_utf8(&buf[..pos]).unwrap_or("");
                    let content_len = hdr
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    let body_start = pos + 4;
                    if total >= body_start + content_len {
                        let body =
                            String::from_utf8_lossy(&buf[body_start..body_start + content_len])
                                .into_owned();
                        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await
                            .unwrap();
                        return body;
                    }
                }
            }
            String::new()
        });

        let webhook_url = format!("http://{addr}/webhook");
        let (st, _, body) = send_json(
            &router,
            Method::POST,
            "/api/alerts/test",
            Some(json!({ "webhook_url": webhook_url })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(body["success"], true);

        let received = server_task.await.unwrap();
        let payload: Value = serde_json::from_str(&received).expect("valid webhook json");
        assert_eq!(payload["event"], "test");
        assert_eq!(payload["app"], "SynDirStat");
        assert!(payload["text"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(payload["content"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[tokio::test]
    async fn web_dir_serves_spa_and_api_fallback_returns_json_404() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let web_dir = dir.path().join("web");
        fs::create_dir_all(&db_dir).unwrap();
        fs::create_dir_all(web_dir.join("assets")).unwrap();
        fs::write(
            web_dir.join("index.html"),
            "<html><body>SynDirStat</body></html>",
        )
        .unwrap();
        fs::write(web_dir.join("assets/app.js"), "console.log('ok');").unwrap();

        let db = Arc::new(Database::new_unchecked_for_test(&db_dir).unwrap());
        let scanner = Arc::new(Scanner::new(Arc::new(RealPlatform)));
        let state =
            AppState::with_options(db, scanner, None, Some(web_dir), env!("CARGO_PKG_VERSION"));
        let router = build_router(state);

        let (st, hdr, body) = send(
            &router,
            Request::builder()
                .uri("/duplicates")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            hdr.get(header::CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        assert!(String::from_utf8_lossy(&body).contains("SynDirStat"));

        let (st_js, hdr_js, _) = send(
            &router,
            Request::builder()
                .uri("/assets/app.js")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_js, StatusCode::OK);
        assert!(
            hdr_js
                .get(header::CACHE_CONTROL)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("immutable")
        );

        let (st_api, _, body_api) =
            send_json(&router, Method::GET, "/api/does_not_exist", None, None).await;
        assert_eq!(st_api, StatusCode::NOT_FOUND);
        assert_eq!(body_api["error"], "API endpoint not found");
    }

    #[tokio::test]
    async fn schedules_settings_history_prune_and_sse_smoke() {
        let (dir, _state, router) = test_app();
        let scan_dir = dir.path().join("sched_target");
        fs::create_dir_all(&scan_dir).unwrap();
        fs::write(scan_dir.join("data.bin"), vec![7u8; 512]).unwrap();

        // Settings validation + save.
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/settings",
            Some(json!({ "alerts": { "webhook_url": "ftp://bad" } })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _, saved_settings) = send_json(
            &router,
            Method::POST,
            "/api/settings",
            Some(json!({
                "theme": "light",
                "exclude_patterns": ["  *.tmp  ", "*.tmp", "node_modules"],
                "alerts": { "webhook_url": "https://example.com/hook", "volume_percent_threshold": 150 }
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(saved_settings["settings"]["theme"], "light");
        assert_eq!(
            saved_settings["settings"]["exclude_patterns"],
            json!(["*.tmp", "node_modules"])
        );
        assert_eq!(
            saved_settings["settings"]["alerts"]["volume_percent_threshold"],
            100
        );

        let (st, _, got_settings) =
            send_json(&router, Method::GET, "/api/settings", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(got_settings["theme"], "light");

        // Schedules CRUD + run.
        let (st, _, created_sched) = send_json(
            &router,
            Method::POST,
            "/api/schedules",
            Some(json!({ "path": scan_dir, "frequency": "daily", "hour": 4, "minute": 15, "enabled": true })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let sched_id = created_sched["schedule"]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(created_sched["schedule"]["next_run_at"].is_string());

        let (st, _, list_sched) =
            send_json(&router, Method::GET, "/api/schedules", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(list_sched["schedules"].as_array().unwrap().len(), 1);

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            &format!("/api/schedules/{sched_id}/run"),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        let (st, _, hist) = send_json(&router, Method::GET, "/api/history", None, None).await;
        assert_eq!(st, StatusCode::OK);
        let snap_id = hist["snapshots"][0]["id"].as_str().unwrap().to_string();

        let (st, headers, _) = send_json(
            &router,
            Method::GET,
            &format!("/api/history/{snap_id}"),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let etag = headers
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();

        let (st_304, _, _) = send(
            &router,
            Request::builder()
                .uri(format!("/api/history/{snap_id}"))
                .header(header::HOST, "localhost:8742")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_304, StatusCode::NOT_MODIFIED);

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/history/prune",
            Some(json!({ "retention_days": 0, "max_snapshots": 0 })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, _, _) = send_json(
            &router,
            Method::DELETE,
            &format!("/api/history/{snap_id}"),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, _, _) = send_json(
            &router,
            Method::DELETE,
            &format!("/api/schedules/{sched_id}"),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // Dedupe rank 404 when no report cached, cancel endpoint, and SSE initial event.
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/duplicates/rank",
            Some(json!({})),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        let (st, _, _) =
            send_json(&router, Method::POST, "/api/duplicates/cancel", None, None).await;
        assert_eq!(st, StatusCode::OK);

        let sse_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/duplicates/events")
                    .header(header::ACCEPT_ENCODING, "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        assert!(sse_resp.headers().get(header::CONTENT_ENCODING).is_none());
        let first_frame = sse_resp
            .into_body()
            .frame()
            .await
            .expect("initial SSE frame")
            .expect("valid frame");
        let text = String::from_utf8_lossy(first_frame.data_ref().unwrap());
        assert!(text.contains("data:"));
    }

    #[tokio::test]
    async fn embedded_web_dist_serves_index_and_accepts_class_color_mode() {
        let (_dir, _state, router) = test_app();

        if !super::embedded_web::EMBEDDED_ASSETS.is_empty() {
            let (st, hdr, body) = send(
                &router,
                Request::builder().uri("/").body(Body::empty()).unwrap(),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
            assert!(
                hdr.get(header::CONTENT_TYPE)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("text/html")
            );
            let html = String::from_utf8_lossy(&body);
            assert!(html.contains("SynDirStat"));
            assert!(html.contains("<div id=\"root\">"));
        }

        let (st, _, saved) = send_json(
            &router,
            Method::POST,
            "/api/settings",
            Some(json!({ "treemap_color_by": "class" })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(saved["settings"]["treemap_color_by"], "class");
    }

    fn url_encode_query_value(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        for b in raw.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'/') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    fn test_crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn png_chunk(chunk_type: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(chunk_type);
        crc_input.extend_from_slice(data);
        out.extend_from_slice(&test_crc32(&crc_input).to_be_bytes());
        out
    }

    fn make_test_png(width: u32, height: u32) -> Vec<u8> {
        use flate2::write::ZlibEncoder;
        use std::io::Write as _;

        let mut png = Vec::from(b"\x89PNG\r\n\x1a\n".as_slice());
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(2); // RGB
        ihdr.push(0); // compression
        ihdr.push(0); // filter
        ihdr.push(0); // interlace
        png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));

        let mut raw_rows = Vec::with_capacity((width as usize * 3 + 1) * height as usize);
        for y in 0..height {
            raw_rows.push(0); // filter none
            let fy = y as f32 / height.max(1) as f32;
            for x in 0..width {
                let fx = x as f32 / width.max(1) as f32;
                let (r, g, b) = if fy < 0.45 {
                    let dx = fx - 0.72;
                    let dy = fy - 0.20;
                    if dx * dx + dy * dy < 0.008 {
                        (255, 242, 160)
                    } else {
                        (
                            (70.0 + 70.0 * fx) as u8,
                            (130.0 + 60.0 * (1.0 - fy)) as u8,
                            (210.0 + 35.0 * (1.0 - fy)) as u8,
                        )
                    }
                } else if fy < 0.65 {
                    let ridge = 0.45 + 0.14 * ((fx * 9.0).sin() * 0.5 + 0.5);
                    if fy < ridge {
                        (115, 160, 215)
                    } else {
                        (62, 74, 88)
                    }
                } else if (0.15..0.32).contains(&fx) && (0.68..0.88).contains(&fy) {
                    (175, 55, 45)
                } else {
                    (
                        (45.0 + 30.0 * fx) as u8,
                        (125.0 + 40.0 * (1.0 - fy)) as u8,
                        48,
                    )
                };
                raw_rows.extend_from_slice(&[r, g, b]);
            }
        }
        let mut enc = ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        enc.write_all(&raw_rows).unwrap();
        let idat = enc.finish().unwrap();
        png.extend_from_slice(&png_chunk(b"IDAT", &idat));
        png.extend_from_slice(&png_chunk(b"IEND", &[]));
        png
    }

    fn make_stored_zip(entry_name: &str, data: &[u8]) -> Vec<u8> {
        let crc = test_crc32(data);
        let size = data.len() as u32;
        let name_bytes = entry_name.as_bytes();
        let name_len = name_bytes.len() as u16;

        let mut out = Vec::new();
        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        let cd_offset = out.len() as u32;
        // Central directory header
        out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk start
        out.extend_from_slice(&0u16.to_le_bytes()); // int attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // ext attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        out.extend_from_slice(name_bytes);

        let cd_size = (out.len() as u32) - cd_offset;
        // End of central directory
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[tokio::test]
    async fn multi_mode_duplicates_supports_exact_image_video_and_archive() {
        let (dir, _state, router) = test_app();
        let root = dir.path().join("multi_tier");
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();

        // Exact duplicates
        let exact_bytes = vec![0x42u8; 4096];
        fs::write(root.join("a/exact_a.bin"), &exact_bytes).unwrap();
        fs::write(root.join("b/exact_b.bin"), &exact_bytes).unwrap();

        // Image duplicates (different resolutions, identical visual content)
        let png_hi = make_test_png(128, 64);
        let png_lo = make_test_png(96, 48);
        fs::write(root.join("a/photo.png"), &png_hi).unwrap();
        fs::write(root.join("b/photo_small.png"), &png_lo).unwrap();

        // Archive + unpacked file duplicate
        let archived_payload = vec![0x7Au8; 2048];
        let zip_bytes = make_stored_zip("docs/manual.bin", &archived_payload);
        fs::write(root.join("a/bundle.zip"), &zip_bytes).unwrap();
        fs::write(root.join("b/manual.bin"), &archived_payload).unwrap();

        // Dummy video files so video mode exercises scan+dispatch cleanly even without ffmpeg
        fs::write(root.join("a/clip.mp4"), vec![0u8; 2048]).unwrap();
        fs::write(root.join("b/clip2.mp4"), vec![0u8; 2048]).unwrap();

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        // 1. Exact mode
        let (st, _, exact_rep) = send_json(
            &router,
            Method::POST,
            "/api/duplicates",
            Some(json!({ "mode": "exact", "min_size": 1024 })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(exact_rep["mode"], "exact");
        assert!(exact_rep["groups_count"].as_u64().unwrap() >= 1);

        // 2. Image mode
        let (st, _, img_rep) = send_json(
            &router,
            Method::POST,
            "/api/duplicates",
            Some(json!({
                "mode": "image",
                "image_params": { "hash_type": "p_hash", "similarity_pct": 90.0 }
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(img_rep["mode"], "image");
        assert_eq!(img_rep["groups_count"], 1);
        assert_eq!(img_rep["groups"][0]["kind"], "image");

        // 3. Archive mode
        let (st, _, arc_rep) = send_json(
            &router,
            Method::POST,
            "/api/duplicates",
            Some(json!({
                "mode": "archive",
                "min_size": 1024,
                "archive_params": { "archive_mode": "header_crc_xray" }
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(arc_rep["mode"], "archive");
        assert!(arc_rep["groups_count"].as_u64().unwrap() >= 1);

        // 4. Video mode
        let (st, _, vid_rep) = send_json(
            &router,
            Method::POST,
            "/api/duplicates",
            Some(json!({
                "mode": "video",
                "video_params": { "hwaccel": "none", "min_size": 512 }
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(vid_rep["mode"], "video");
    }

    #[tokio::test]
    async fn media_capabilities_image_preview_and_path_confinement() {
        let (dir, _state, router) = test_app();
        let root = dir.path().join("media_root");
        let outside = dir.path().join("outside_secret");
        fs::create_dir_all(root.join("photos")).unwrap();
        fs::create_dir_all(root.join("@eaDir")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let png_bytes = make_test_png(200, 100);
        let img_path = root.join("photos/sample.png");
        fs::write(&img_path, &png_bytes).unwrap();

        let corrupt_jpg = root.join("photos/corrupt.jpg");
        let corrupt_bytes = b"\xFF\xD8\xFF\xE0not_a_real_jpeg_stream";
        fs::write(&corrupt_jpg, corrupt_bytes).unwrap();

        let txt_path = root.join("photos/notes.txt");
        fs::write(&txt_path, b"not an image").unwrap();

        let eadir_img = root.join("@eaDir/thumb.jpg");
        fs::write(&eadir_img, &png_bytes).unwrap();

        let secret_png = outside.join("secret.png");
        fs::write(&secret_png, &png_bytes).unwrap();

        #[cfg(unix)]
        let symlink_escape = {
            let link = root.join("photos/escape.png");
            std::os::unix::fs::symlink(&secret_png, &link).unwrap();
            link
        };

        // Scan root so it becomes an authorized snapshot root.
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        // Capabilities endpoint
        let (st, _, caps) =
            send_json(&router, Method::GET, "/api/media/capabilities", None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(caps["ffmpeg_available"].is_boolean());
        assert!(caps["hwaccels"].is_array());
        assert!(caps["vaapi"].is_boolean());
        assert!(caps["qsv"].is_boolean());
        assert!(caps["onnx_model_available"].is_boolean());

        // Resized PNG preview (200x100 with max_dim=64 -> 64x32)
        let img_uri = format!(
            "/api/media/image?path={}&max_dim=64",
            url_encode_query_value(&img_path.to_string_lossy())
        );
        let (st, hdr, body) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&img_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(hdr.get(header::CONTENT_TYPE).unwrap(), "image/png");
        assert_eq!(
            hdr.get(header::CACHE_CONTROL).unwrap(),
            "private, max-age=300"
        );
        assert_eq!(hdr.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        assert_eq!(&body[..8], b"\x89PNG\r\n\x1a\n");
        let out_w = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
        let out_h = u32::from_be_bytes([body[20], body[21], body[22], body[23]]);
        assert_eq!((out_w, out_h), (64, 32));

        // raw=1 returns original bytes verbatim
        let raw_uri = format!(
            "/api/media/image?path={}&raw=1",
            url_encode_query_value(&img_path.to_string_lossy())
        );
        let (st_raw, _, body_raw) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&raw_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_raw, StatusCode::OK);
        assert_eq!(body_raw, png_bytes);

        // Corrupt JPEG returns 422 Unprocessable Entity by default (without raw=1)
        let corrupt_uri = format!(
            "/api/media/image?path={}",
            url_encode_query_value(&corrupt_jpg.to_string_lossy())
        );
        let (st_corrupt, _, _) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&corrupt_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_corrupt, StatusCode::UNPROCESSABLE_ENTITY);

        // Corrupt JPEG with raw=1 still serves the raw bytes
        let corrupt_raw_uri = format!(
            "/api/media/image?path={}&raw=1",
            url_encode_query_value(&corrupt_jpg.to_string_lossy())
        );
        let (st_corrupt_raw, hdr_corrupt, body_corrupt) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&corrupt_raw_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_corrupt_raw, StatusCode::OK);
        assert_eq!(hdr_corrupt.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
        assert_eq!(body_corrupt, corrupt_bytes);

        // Reject path traversal & outside files
        for bad in [
            "/etc/passwd".to_string(),
            format!("{}/../../etc/passwd", root.display()),
            secret_png.to_string_lossy().into_owned(),
            eadir_img.to_string_lossy().into_owned(),
            root.join("photos").to_string_lossy().into_owned(),
        ] {
            let uri = format!("/api/media/image?path={}", url_encode_query_value(&bad));
            let (st_bad, _, _) = send(
                &router,
                Request::builder()
                    .uri(&uri)
                    .header(header::HOST, "localhost:8742")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_bad, StatusCode::FORBIDDEN, "must reject {bad}");
        }

        #[cfg(unix)]
        {
            let uri = format!(
                "/api/media/image?path={}",
                url_encode_query_value(&symlink_escape.to_string_lossy())
            );
            let (st_sym, _, _) = send(
                &router,
                Request::builder()
                    .uri(&uri)
                    .header(header::HOST, "localhost:8742")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_sym, StatusCode::FORBIDDEN);
        }

        // Reject .txt non-image file
        let txt_uri = format!(
            "/api/media/image?path={}",
            url_encode_query_value(&txt_path.to_string_lossy())
        );
        let (st_txt, _, _) = send(
            &router,
            Request::builder()
                .uri(&txt_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_txt, StatusCode::BAD_REQUEST);

        // Auth enforcement when password is enabled
        let (st_pw, hdr_pw, _) = send_json(
            &router,
            Method::POST,
            "/api/auth/password",
            Some(json!({ "current_password": "", "new_password": "secret123" })),
            None,
        )
        .await;
        assert_eq!(st_pw, StatusCode::OK);
        let cookie = hdr_pw
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let (st_unauth, _, _) =
            send_json(&router, Method::GET, "/api/media/capabilities", None, None).await;
        assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

        let (st_unauth_img, _, _) = send(
            &router,
            Request::builder()
                .uri(&img_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_unauth_img, StatusCode::UNAUTHORIZED);

        let (st_auth_img, _, _) = send(
            &router,
            Request::builder()
                .uri(&img_uri)
                .header(header::HOST, "localhost:8742")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_auth_img, StatusCode::OK);
    }

    #[tokio::test]
    async fn media_video_range_streaming_and_gzip_skip() {
        let (dir, _state, router) = test_app();
        let root = dir.path().join("video_root");
        fs::create_dir_all(&root).unwrap();

        let payload: Vec<u8> = (0u8..=255).cycle().take(1024).collect();
        let video_path = root.join("sample.mp4");
        fs::write(&video_path, &payload).unwrap();

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        let video_uri = format!(
            "/api/media/video?path={}",
            url_encode_query_value(&video_path.to_string_lossy())
        );

        // Full 200 OK (with Accept-Encoding: gzip -> must NOT compress /api/media/*)
        let (st_full, hdr_full, body_full) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&video_uri)
                .header(header::HOST, "localhost:8742")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_full, StatusCode::OK);
        assert_eq!(hdr_full.get(header::CONTENT_TYPE).unwrap(), "video/mp4");
        assert_eq!(hdr_full.get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(hdr_full.get(header::CONTENT_LENGTH).unwrap(), "1024");
        assert!(hdr_full.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(body_full, payload);

        // HEAD request skips gzip and preserves Content-Length
        let (st_head, hdr_head, body_head) = send(
            &router,
            Request::builder()
                .method(Method::HEAD)
                .uri(&video_uri)
                .header(header::HOST, "localhost:8742")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_head, StatusCode::OK);
        assert!(hdr_head.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(hdr_head.get(header::CONTENT_LENGTH).unwrap(), "1024");
        assert!(body_head.is_empty());

        // Range: bytes=0-15 -> 206 Partial Content
        let (st_part, hdr_part, body_part) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&video_uri)
                .header(header::HOST, "localhost:8742")
                .header(header::RANGE, "bytes=0-15")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_part, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            hdr_part.get(header::CONTENT_RANGE).unwrap(),
            "bytes 0-15/1024"
        );
        assert_eq!(hdr_part.get(header::ACCEPT_RANGES).unwrap(), "bytes");
        assert_eq!(hdr_part.get(header::CONTENT_LENGTH).unwrap(), "16");
        assert_eq!(
            hdr_part.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        assert!(hdr_part.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(body_part, &payload[0..16]);

        // Range: bytes=-10 -> last 10 bytes
        let (st_suf, hdr_suf, body_suf) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&video_uri)
                .header(header::HOST, "localhost:8742")
                .header(header::RANGE, "bytes=-10")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_suf, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            hdr_suf.get(header::CONTENT_RANGE).unwrap(),
            "bytes 1014-1023/1024"
        );
        assert_eq!(body_suf, &payload[1014..1024]);

        // Unsatisfiable range -> 416
        let (st_416, hdr_416, _) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&video_uri)
                .header(header::HOST, "localhost:8742")
                .header(header::RANGE, "bytes=999999-")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_416, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(hdr_416.get(header::CONTENT_RANGE).unwrap(), "bytes */1024");

        // Reject path traversal on video endpoint
        let (st_trav, _, _) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/media/video?path=/etc/passwd")
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_trav, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn scan_roots_env_enforces_containment_across_endpoints() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let allowed_root = dir.path().join("allowed");
        let outside_root = dir.path().join("outside");
        fs::create_dir_all(&db_dir).unwrap();
        fs::create_dir_all(&allowed_root).unwrap();
        fs::create_dir_all(&outside_root).unwrap();

        let png = make_test_png(32, 32);
        let inside_png = allowed_root.join("ok.png");
        let outside_png = outside_root.join("secret.png");
        let keeper_ok = allowed_root.join("k.bin");
        let outside_target = outside_root.join("t.bin");
        fs::write(&inside_png, &png).unwrap();
        fs::write(&outside_png, &png).unwrap();
        fs::write(&keeper_ok, vec![1u8; 256]).unwrap();
        fs::write(&outside_target, vec![1u8; 256]).unwrap();

        let db = Arc::new(Database::new_unchecked_for_test(&db_dir).unwrap());
        let scanner = Arc::new(Scanner::new(Arc::new(RealPlatform)));

        // Pre-populate DB with an outside snapshot and schedule to ensure media.rs never promotes them.
        let outside_snap = scanner
            .scan_path(&outside_root, ScanOptions::default())
            .unwrap();
        db.save_snapshot(&outside_snap).unwrap();
        let mut outside_sched = syndirstat_core::models::ScanSchedule {
            path: outside_root.to_string_lossy().into_owned(),
            frequency: "daily".into(),
            hour: 3,
            minute: 0,
            weekday: 0,
            enabled: true,
            ..Default::default()
        };
        db.save_schedule(&mut outside_sched).unwrap();

        let state = AppState::with_options_and_config(
            db,
            scanner,
            None,
            None,
            vec![allowed_root.clone()],
            false,
            env!("CARGO_PKG_VERSION"),
        );
        let router = build_router(state);

        // /api/scan rejects outside root
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": outside_root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // /api/schedules rejects outside root
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/schedules",
            Some(json!({ "path": outside_root, "frequency": "daily" })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // /api/remediate/plan rejects outside scan_root and outside target_paths
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/remediate/plan",
            Some(json!({
                "action": "recycle",
                "scan_root": outside_root,
                "operations": [{
                    "group_id": "g1",
                    "keeper_path": keeper_ok,
                    "target_paths": [outside_target]
                }]
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/remediate/plan",
            Some(json!({
                "action": "recycle",
                "scan_root": allowed_root,
                "operations": [{
                    "group_id": "g1",
                    "keeper_path": keeper_ok,
                    "target_paths": [outside_target]
                }]
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // /api/remediate/execute rejects outside target_paths
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/remediate/execute",
            Some(json!({
                "action": "recycle",
                "dry_run": true,
                "scan_root": allowed_root,
                "operations": [{
                    "group_id": "g1",
                    "keeper_path": keeper_ok,
                    "target_paths": [outside_target]
                }]
            })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // /api/media/image must NOT promote outside DB snapshot/schedule root
        let out_uri = format!(
            "/api/media/image?path={}",
            url_encode_query_value(&outside_png.to_string_lossy())
        );
        let (st_out_media, _, _) = send(
            &router,
            Request::builder()
                .uri(&out_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_out_media, StatusCode::FORBIDDEN);

        // Allowed root works for both /api/scan and /api/media/image
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": allowed_root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        let in_uri = format!(
            "/api/media/image?path={}",
            url_encode_query_value(&inside_png.to_string_lossy())
        );
        let (st_in_media, _, _) = send(
            &router,
            Request::builder()
                .uri(&in_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_in_media, StatusCode::OK);
    }

    #[tokio::test]
    async fn csv_export_escapes_formula_injection_and_logout_revokes_cookie() {
        let (dir, _state, router) = test_app();
        let root = dir.path().join("csv_root");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("=cmd.txt"), b"x").unwrap();

        // Direct write_csv_field coverage
        let mut buf = Vec::new();
        super::write_csv_field(&mut buf, "=SUM(A1)").unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "\"'=SUM(A1)\"");
        for prefix in ["+1", "-2", "@foo", "\tbar", "\rbaz"] {
            let mut b = Vec::new();
            super::write_csv_field(&mut b, prefix).unwrap();
            let s = String::from_utf8(b).unwrap();
            assert!(s.starts_with("\"'"), "must prefix-quote {prefix}: {s}");
        }

        // End-to-end /api/export?format=csv escaping
        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        let (st_csv, _, body_csv) = send(
            &router,
            Request::builder()
                .uri("/api/export?format=csv")
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_csv, StatusCode::OK);
        let csv_text = String::from_utf8(body_csv).unwrap();
        assert!(csv_text.contains("\"'=cmd.txt\""));

        // Auth logout revokes existing cookie server-side
        let (st, hdr, _) = send_json(
            &router,
            Method::POST,
            "/api/auth/password",
            Some(json!({ "current_password": "", "new_password": "secret123" })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let cookie = hdr
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let (st_ok, _, _) =
            send_json(&router, Method::GET, "/api/volumes", None, Some(&cookie)).await;
        assert_eq!(st_ok, StatusCode::OK);

        let (st_logout, _, _) = send_json(
            &router,
            Method::POST,
            "/api/auth/logout",
            None,
            Some(&cookie),
        )
        .await;
        assert_eq!(st_logout, StatusCode::OK);

        let (st_revoked, _, _) =
            send_json(&router, Method::GET, "/api/volumes", None, Some(&cookie)).await;
        assert_eq!(st_revoked, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn apply_remediation_outcome_computes_image_video_reclaimable_bytes_and_counts() {
        use syndirstat_core::models::{DuplicateGroup, DuplicateItem};
        use syndirstat_core::remediate::ItemOutcome;

        let mk = |path: &str, size: u64, is_keeper: bool| DuplicateItem {
            path: path.to_string(),
            name: path.rsplit('/').next().unwrap_or(path).to_string(),
            size,
            allocated: size,
            mtime: 100,
            dev: 1,
            ino: 1,
            is_keeper,
            ..Default::default()
        };

        let mut report = DuplicateReport {
            groups_count: 2,
            file_groups_count: 2,
            duplicate_files_count: 4,
            reclaimable_bytes: 10_500,
            physical_reclaimable_bytes: 10_500,
            groups: vec![
                DuplicateGroup {
                    id: "img1".to_string(),
                    kind: DedupeGroupKind::Image,
                    size: 5000,
                    reclaimable_bytes: 3500,
                    physical_reclaimable_bytes: 3500,
                    items: vec![
                        mk("/vol/img_keep.png", 5000, true),
                        mk("/vol/img_a.png", 2000, false),
                        mk("/vol/img_b.png", 1500, false),
                    ],
                    ..Default::default()
                },
                DuplicateGroup {
                    id: "vid1".to_string(),
                    kind: DedupeGroupKind::Video,
                    size: 10_000,
                    reclaimable_bytes: 7000,
                    physical_reclaimable_bytes: 7000,
                    items: vec![
                        mk("/vol/vid_keep.mp4", 10_000, true),
                        mk("/vol/vid_a.mp4", 4000, false),
                        mk("/vol/vid_b.mp4", 3000, false),
                    ],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let outcome = RemediationOutcome {
            dry_run: false,
            succeeded: 1,
            failed: 0,
            apparent_bytes: 2000,
            physical_freed_bytes: 2000,
            results: vec![ItemOutcome {
                group_id: "img1".to_string(),
                keeper_path: "/vol/img_keep.png".to_string(),
                target_path: "/vol/img_a.png".to_string(),
                dest_path: Some("/vol/#recycle/img_a.png".to_string()),
                succeeded: true,
                skipped: false,
                apparent_bytes: 2000,
                physical_freed_bytes: 2000,
                error: None,
            }],
        };

        apply_remediation_outcome_to_report(&mut report, RemediationAction::Recycle, &outcome);
        assert_eq!(report.groups[0].reclaimable_bytes, 1500);
        assert_eq!(report.groups[1].reclaimable_bytes, 7000);
        assert_eq!(report.file_groups_count, 2);
        assert_eq!(report.folder_groups_count, 0);
        assert_eq!(report.reclaimable_bytes, 8500);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn media_dangling_symlink_and_static_fallback_escape_return_forbidden() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        let web_dir = dir.path().join("web");
        let scan_root = dir.path().join("scan");
        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&db_dir).unwrap();
        fs::create_dir_all(&web_dir).unwrap();
        fs::create_dir_all(&scan_root).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        fs::write(web_dir.join("index.html"), "<html>ok</html>").unwrap();
        let secret_txt = outside_dir.join("secret.txt");
        fs::write(&secret_txt, "top-secret").unwrap();
        std::os::unix::fs::symlink(&secret_txt, web_dir.join("escape.txt")).unwrap();

        let existing_out_png = outside_dir.join("exists.png");
        fs::write(&existing_out_png, make_test_png(16, 16)).unwrap();
        let missing_out_png = outside_dir.join("does_not_exist.png");
        let link_existing = scan_root.join("link_existing.png");
        let link_dangling = scan_root.join("link_dangling.png");
        std::os::unix::fs::symlink(&existing_out_png, &link_existing).unwrap();
        std::os::unix::fs::symlink(&missing_out_png, &link_dangling).unwrap();

        let db = Arc::new(Database::new_unchecked_for_test(&db_dir).unwrap());
        let scanner = Arc::new(Scanner::new(Arc::new(RealPlatform)));
        let state =
            AppState::with_options(db, scanner, None, Some(web_dir), env!("CARGO_PKG_VERSION"));
        let router = build_router(state);

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": scan_root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        // Static fallback symlink escape is rejected with 403
        let (st_static, _, body_static) = send(
            &router,
            Request::builder()
                .uri("/escape.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_static, StatusCode::FORBIDDEN);
        assert!(!String::from_utf8_lossy(&body_static).contains("top-secret"));

        // Both existing and dangling symlink escapes return uniform 403 Forbidden
        for p in [link_existing, link_dangling] {
            let uri = format!(
                "/api/media/image?path={}",
                url_encode_query_value(&p.to_string_lossy())
            );
            let (st_media, _, _) = send(
                &router,
                Request::builder()
                    .uri(&uri)
                    .header(header::HOST, "localhost:8742")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            assert_eq!(st_media, StatusCode::FORBIDDEN);
        }
    }

    #[tokio::test]
    async fn media_storyboard_serves_cached_jpeg_and_rejects_traversal_and_symlinks() {
        use syndirstat_core::models::VideoStoryboard;

        let (dir, state, router) = test_app();
        let root = dir.path().join("storyboard_root");
        fs::create_dir_all(&root).unwrap();

        let cached_mp4 = root.join("cached.mp4");
        fs::write(&cached_mp4, b"synthetic-mp4-container-bytes").unwrap();
        let corrupt_mp4 = root.join("corrupt.mp4");
        fs::write(&corrupt_mp4, b"not-a-valid-mp4-stream").unwrap();

        #[cfg(unix)]
        let intra_symlink = {
            let link = root.join("link_inside.mp4");
            std::os::unix::fs::symlink(&cached_mp4, &link).unwrap();
            link
        };

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        let meta = fs::metadata(&cached_mp4).unwrap();
        let mtime_ns: i128 = {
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
        };
        let canon_cached = fs::canonicalize(&cached_mp4).unwrap();
        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9];
        state
            .db
            .put_cached_video_storyboard(
                &canon_cached.to_string_lossy(),
                mtime_ns,
                meta.len(),
                &VideoStoryboard {
                    frames: 5,
                    duration_ms: 12_345,
                    jpeg_bytes: fake_jpeg.clone(),
                },
            )
            .unwrap();

        let cached_uri = format!(
            "/api/media/video/storyboard?path={}&frames=5",
            url_encode_query_value(&cached_mp4.to_string_lossy())
        );
        let (st_ok, hdr_ok, body_ok) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&cached_uri)
                .header(header::HOST, "localhost:8742")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_ok, StatusCode::OK);
        assert_eq!(hdr_ok.get(header::CONTENT_TYPE).unwrap(), "image/jpeg");
        assert_eq!(hdr_ok.get("x-storyboard-frames").unwrap(), "5");
        assert_eq!(hdr_ok.get("x-storyboard-duration-ms").unwrap(), "12345");
        assert_eq!(
            hdr_ok.get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        assert!(hdr_ok.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(body_ok, fake_jpeg);

        // `frames=0` normalizes to default `5` before clamping to `3..=8`, matching `generate_video_storyboard`.
        let zero_frames_uri = format!(
            "/api/media/video/storyboard?path={}&frames=0",
            url_encode_query_value(&cached_mp4.to_string_lossy())
        );
        let (st_zero, hdr_zero, body_zero) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&zero_frames_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_zero, StatusCode::OK);
        assert_eq!(hdr_zero.get("x-storyboard-frames").unwrap(), "5");
        assert_eq!(body_zero, fake_jpeg);

        // Traversal outside scan root is rejected with 403 Forbidden.
        let trav_uri = format!(
            "/api/media/video/storyboard?path={}",
            url_encode_query_value(&format!("{}/../../etc/passwd", root.display()))
        );
        let (st_trav, _, _) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&trav_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_trav, StatusCode::FORBIDDEN);

        // Symlink inside scan root pointing to another file is rejected (403) by O_NOFOLLOW / confinement.
        #[cfg(unix)]
        {
            for base in ["/api/media/video/storyboard", "/api/media/video"] {
                let sym_uri = format!(
                    "{base}?path={}",
                    url_encode_query_value(&intra_symlink.to_string_lossy())
                );
                let (st_sym, _, _) = send(
                    &router,
                    Request::builder()
                        .method(Method::GET)
                        .uri(&sym_uri)
                        .header(header::HOST, "localhost:8742")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await;
                assert_eq!(
                    st_sym,
                    StatusCode::FORBIDDEN,
                    "must reject symlink on {base}"
                );
            }
        }

        // Uncached corrupt .mp4 (or missing ffmpeg) returns 422 Unprocessable Entity.
        let corrupt_uri = format!(
            "/api/media/video/storyboard?path={}",
            url_encode_query_value(&corrupt_mp4.to_string_lossy())
        );
        let (st_corrupt, _, _) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&corrupt_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_corrupt, StatusCode::UNPROCESSABLE_ENTITY);

        // Auth enforcement when password is enabled.
        let (st_pw, hdr_pw, _) = send_json(
            &router,
            Method::POST,
            "/api/auth/password",
            Some(json!({ "current_password": "", "new_password": "secret123" })),
            None,
        )
        .await;
        assert_eq!(st_pw, StatusCode::OK);
        let cookie = hdr_pw
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let (st_unauth, _, _) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&cached_uri)
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_unauth, StatusCode::UNAUTHORIZED);

        let (st_auth, _, body_auth) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(&cached_uri)
                .header(header::HOST, "localhost:8742")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_auth, StatusCode::OK);
        assert_eq!(body_auth, fake_jpeg);
    }

    #[tokio::test]
    async fn streaming_snapshot_and_export_deliver_valid_gzip_and_plain_json_and_csv() {
        let (dir, _state, router) = test_app();
        let root = dir.path().join("stream_root");
        fs::create_dir_all(root.join("sub")).unwrap();
        // Create enough files so JSON and CSV payloads exceed 64 KiB and exercise multi-chunk streaming.
        for i in 0..600 {
            fs::write(
                root.join("sub")
                    .join(format!("streaming_payload_sample_file_{i:04}.txt")),
                b"hello",
            )
            .unwrap();
        }

        let (st, _, _) = send_json(
            &router,
            Method::POST,
            "/api/scan",
            Some(json!({ "path": root })),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        wait_for_scan_done(&router, None, None).await;

        let (st_latest, hdr_latest, body_latest) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/scan/latest")
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_latest, StatusCode::OK);
        assert!(body_latest.len() > 64 * 1024);
        assert_eq!(
            hdr_latest.get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        let etag = hdr_latest
            .get(header::ETAG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let latest_json: Value =
            serde_json::from_slice(&body_latest).expect("valid plain latest JSON");
        let snap_id = latest_json["id"].as_str().unwrap().to_string();
        assert_eq!(
            latest_json["root"]["children"][0]["children"]
                .as_array()
                .unwrap()
                .len(),
            600
        );

        let (st_latest_gz, hdr_latest_gz, body_latest_gz) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/scan/latest")
                .header(header::HOST, "localhost:8742")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_latest_gz, StatusCode::OK);
        assert_eq!(hdr_latest_gz.get(header::CONTENT_ENCODING).unwrap(), "gzip");
        let mut latest_gz_str = String::new();
        GzDecoder::new(body_latest_gz.as_slice())
            .read_to_string(&mut latest_gz_str)
            .expect("valid gzip on /api/scan/latest");
        let latest_gz_json: Value = serde_json::from_str(&latest_gz_str).unwrap();
        assert_eq!(latest_gz_json["id"], snap_id);

        // History item streaming + 304 preservation.
        let (st_hist_gz, hdr_hist_gz, body_hist_gz) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/history/{snap_id}"))
                .header(header::HOST, "localhost:8742")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_hist_gz, StatusCode::OK);
        assert_eq!(hdr_hist_gz.get(header::CONTENT_ENCODING).unwrap(), "gzip");
        let mut hist_gz_str = String::new();
        GzDecoder::new(body_hist_gz.as_slice())
            .read_to_string(&mut hist_gz_str)
            .expect("valid gzip on /api/history/{id}");
        let hist_gz_json: Value = serde_json::from_str(&hist_gz_str).unwrap();
        assert_eq!(hist_gz_json["id"], snap_id);

        let (st_304, _, _) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/history/{snap_id}"))
                .header(header::HOST, "localhost:8742")
                .header(header::IF_NONE_MATCH, etag.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_304, StatusCode::NOT_MODIFIED);

        // /api/export?format=json plain & gzip.
        let (st_exp_json, hdr_exp_json, body_exp_json) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/export?format=json")
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_exp_json, StatusCode::OK);
        assert!(body_exp_json.len() > 64 * 1024);
        assert_eq!(
            hdr_exp_json.get(header::CONTENT_TYPE).unwrap(),
            "application/json; charset=utf-8"
        );
        assert!(
            hdr_exp_json
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap()
                .contains(".json\"")
        );
        let exp_json: Value = serde_json::from_slice(&body_exp_json).expect("valid exported JSON");
        assert_eq!(exp_json["id"], snap_id);

        let (st_exp_json_gz, hdr_exp_json_gz, body_exp_json_gz) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/export?format=json")
                .header(header::HOST, "localhost:8742")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_exp_json_gz, StatusCode::OK);
        assert_eq!(
            hdr_exp_json_gz.get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        let mut exp_json_gz_str = String::new();
        GzDecoder::new(body_exp_json_gz.as_slice())
            .read_to_string(&mut exp_json_gz_str)
            .expect("valid gzip on /api/export?format=json");
        let exp_json_gz: Value = serde_json::from_str(&exp_json_gz_str).unwrap();
        assert_eq!(exp_json_gz["id"], snap_id);

        // /api/export?format=csv plain & gzip.
        let (st_exp_csv, hdr_exp_csv, body_exp_csv) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/export?format=csv")
                .header(header::HOST, "localhost:8742")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_exp_csv, StatusCode::OK);
        assert!(body_exp_csv.len() > 64 * 1024);
        assert_eq!(
            hdr_exp_csv.get(header::CONTENT_TYPE).unwrap(),
            "text/csv; charset=utf-8"
        );
        assert!(
            hdr_exp_csv
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap()
                .contains(".csv\"")
        );
        let csv_plain = String::from_utf8(body_exp_csv).unwrap();
        assert!(
            csv_plain
                .starts_with("Path,Name,Type,Size_Bytes,Allocated_Bytes,Files,Folders,Modified\n")
        );
        assert_eq!(csv_plain.lines().count(), 603);

        let (st_exp_csv_gz, hdr_exp_csv_gz, body_exp_csv_gz) = send(
            &router,
            Request::builder()
                .method(Method::GET)
                .uri("/api/export?format=csv")
                .header(header::HOST, "localhost:8742")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(st_exp_csv_gz, StatusCode::OK);
        assert_eq!(
            hdr_exp_csv_gz.get(header::CONTENT_ENCODING).unwrap(),
            "gzip"
        );
        let mut csv_gz_str = String::new();
        GzDecoder::new(body_exp_csv_gz.as_slice())
            .read_to_string(&mut csv_gz_str)
            .expect("valid gzip on /api/export?format=csv");
        assert_eq!(csv_gz_str, csv_plain);
    }

    #[tokio::test]
    async fn scheduled_scan_runs_auto_dedupe_persists_metrics_and_fires_digest_webhook() {
        let dir = TempDir::new().unwrap();
        let db_dir = dir.path().join("db");
        fs::create_dir_all(&db_dir).unwrap();
        let db = Arc::new(Database::new_unchecked_for_test(&db_dir).unwrap());
        let scanner = Arc::new(Scanner::new(Arc::new(RealPlatform)));
        let state = AppState::with_options_and_config(
            db,
            scanner,
            None,
            None,
            Vec::new(),
            true,
            env!("CARGO_PKG_VERSION"),
        );
        let router = build_router(Arc::clone(&state));

        let scan_root = dir.path().join("dup_media");
        fs::create_dir_all(&scan_root).unwrap();
        let dup_payload = vec![0x5Au8; 70 * 1024];
        fs::write(scan_root.join("alpha.bin"), &dup_payload).unwrap();
        fs::write(scan_root.join("beta.bin"), &dup_payload).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hook_addr = listener.local_addr().unwrap();
        let hook_url = format!("http://{hook_addr}/hook");
        let (tx_hook, mut rx_hook) = tokio::sync::mpsc::channel::<Value>(4);
        let hook_srv = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let tx = tx_hook.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 1024];
                    let mut header_end: Option<usize> = None;
                    let mut content_len: usize = 0;
                    loop {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&tmp[..n]);
                                if header_end.is_none()
                                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                                {
                                    let end = pos + 4;
                                    header_end = Some(end);
                                    let hdrs = String::from_utf8_lossy(&buf[..end]);
                                    for line in hdrs.lines() {
                                        if let Some((k, v)) = line.split_once(':')
                                            && k.trim().eq_ignore_ascii_case("content-length")
                                        {
                                            content_len = v.trim().parse().unwrap_or(0);
                                        }
                                    }
                                }
                                if let Some(end) = header_end
                                    && buf.len() >= end + content_len
                                {
                                    if let Ok(val) = serde_json::from_slice::<Value>(
                                        &buf[end..end + content_len],
                                    ) {
                                        let _ = tx.send(val).await;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    let _ = sock
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let (st_set, _, _) = send_json(
            &router,
            Method::POST,
            "/api/settings",
            Some(json!({
                "alerts": {
                    "webhook_url": hook_url,
                    "volume_percent_threshold": 0,
                    "growth_gb_threshold": 0
                }
            })),
            None,
        )
        .await;
        assert_eq!(st_set, StatusCode::OK);

        let (st_sched, _, created_sched) = send_json(
            &router,
            Method::POST,
            "/api/schedules",
            Some(json!({
                "path": scan_root,
                "frequency": "daily",
                "hour": 3,
                "minute": 0,
                "enabled": true,
                "auto_dedupe_mode": "exact",
                "dedupe_alert_gb": 0.00001
            })),
            None,
        )
        .await;
        assert_eq!(st_sched, StatusCode::OK);
        let sched_id = created_sched["schedule"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let (st_run, _, _) = send_json(
            &router,
            Method::POST,
            &format!("/api/schedules/{sched_id}/run"),
            None,
            None,
        )
        .await;
        assert_eq!(st_run, StatusCode::OK);

        let mut completed_sched: Option<Value> = None;
        for _ in 0..200 {
            let (st_list, _, list_body) =
                send_json(&router, Method::GET, "/api/schedules", None, None).await;
            assert_eq!(st_list, StatusCode::OK);
            let sched_obj = list_body["schedules"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"].as_str() == Some(sched_id.as_str()))
                .cloned();
            if let Some(s) = sched_obj
                && s["last_status"].as_str() == Some("ok")
            {
                completed_sched = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let sched_done =
            completed_sched.expect("scheduled scan + dedupe should reach last_status=ok");
        assert_eq!(sched_done["last_status"], "ok");
        assert_eq!(sched_done["last_dedupe_groups"], 1);
        assert!(
            sched_done["last_dedupe_reclaimable_bytes"]
                .as_u64()
                .is_some_and(|b| b > 0)
        );
        assert!(
            sched_done["last_dedupe_at"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );

        let digest_payload = tokio::time::timeout(Duration::from_secs(3), rx_hook.recv())
            .await
            .expect("webhook digest should arrive")
            .expect("webhook channel should yield payload");
        assert_eq!(digest_payload["event"], "scheduled_dedupe_digest");
        assert_eq!(digest_payload["mode"], "exact");
        assert_eq!(digest_payload["groups_count"], 1);
        assert!(
            digest_payload["physical_reclaimable_bytes"]
                .as_u64()
                .is_some_and(|b| b > 0)
        );
        assert!(
            digest_payload["text"]
                .as_str()
                .is_some_and(|t| !t.is_empty())
        );

        // Updating schedule settings preserves existing last_dedupe_* metrics.
        let (st_upd, _, updated_sched) = send_json(
            &router,
            Method::PUT,
            &format!("/api/schedules/{sched_id}"),
            Some(json!({
                "path": scan_root,
                "frequency": "daily",
                "hour": 5,
                "minute": 30,
                "enabled": true,
                "auto_dedupe_mode": "exact",
                "dedupe_alert_gb": 0.00001
            })),
            None,
        )
        .await;
        assert_eq!(st_upd, StatusCode::OK);
        assert_eq!(updated_sched["schedule"]["last_dedupe_groups"], 1);
        assert_eq!(
            updated_sched["schedule"]["last_dedupe_reclaimable_bytes"],
            sched_done["last_dedupe_reclaimable_bytes"]
        );

        hook_srv.abort();
    }

    #[tokio::test]
    async fn scheduled_dedupe_skips_cleanly_when_manual_dedupe_is_active() {
        use std::sync::atomic::Ordering;

        let (dir, state, router) = test_app();
        let scan_root = dir.path().join("busy_dedupe");
        fs::create_dir_all(&scan_root).unwrap();
        let dup_payload = vec![0x33u8; 70 * 1024];
        fs::write(scan_root.join("one.bin"), &dup_payload).unwrap();
        fs::write(scan_root.join("two.bin"), &dup_payload).unwrap();

        let (st_sched, _, created_sched) = send_json(
            &router,
            Method::POST,
            "/api/schedules",
            Some(json!({
                "path": scan_root,
                "frequency": "daily",
                "hour": 3,
                "minute": 0,
                "enabled": true,
                "auto_dedupe_mode": "exact",
                "dedupe_alert_gb": 0.0
            })),
            None,
        )
        .await;
        assert_eq!(st_sched, StatusCode::OK);
        let sched_id = created_sched["schedule"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        state.dedupe_active.store(true, Ordering::Release);
        let (st_run, _, _) = send_json(
            &router,
            Method::POST,
            &format!("/api/schedules/{sched_id}/run"),
            None,
            None,
        )
        .await;
        assert_eq!(st_run, StatusCode::OK);

        let mut completed_sched: Option<Value> = None;
        for _ in 0..200 {
            let (st_list, _, list_body) =
                send_json(&router, Method::GET, "/api/schedules", None, None).await;
            assert_eq!(st_list, StatusCode::OK);
            let sched_obj = list_body["schedules"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"].as_str() == Some(sched_id.as_str()))
                .cloned();
            if let Some(s) = sched_obj
                && s["last_status"].as_str() == Some("ok")
            {
                completed_sched = Some(s);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        state.dedupe_active.store(false, Ordering::Release);

        let sched_done = completed_sched.expect("scheduled scan should finish with last_status=ok");
        assert_eq!(sched_done["last_status"], "ok");
        assert_eq!(
            sched_done["last_dedupe_note"],
            "Skipped: manual dedupe active"
        );
        assert!(sched_done.get("last_dedupe_groups").is_none());
        assert!(sched_done.get("last_dedupe_reclaimable_bytes").is_none());
    }
}

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use serde::Serialize;
use syndirstat_core::models::{
    AlertConfig, DedupeMode, ScanSnapshot, SnapshotSummary, now_rfc3339,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const MAX_RESPONSE_BYTES: u64 = 64 * 1024;
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);

pub fn allow_local_webhooks_from_env() -> bool {
    std::env::var("SYNDIRSTAT_ALLOW_LOCAL_WEBHOOKS")
        .ok()
        .as_deref()
        == Some("1")
}

pub(crate) fn is_blocked_webhook_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_ipv4(mapped);
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

fn is_blocked_ipv4(v4: Ipv4Addr) -> bool {
    v4.is_loopback()
        || v4.is_link_local()
        || v4.is_multicast()
        || v4.is_unspecified()
        || v4.octets()[0] == 0
}

fn is_zero_f64(v: &f64) -> bool {
    *v == 0.0
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct AlertPayload {
    pub event: String,
    pub app: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub volume_percent: f64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub growth_bytes: i64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub total_bytes: u64,
    pub timestamp: String,
    pub text: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize)]
struct DedupeDigestPayload {
    event: String,
    app: String,
    root_path: String,
    mode: DedupeMode,
    groups_count: usize,
    physical_reclaimable_bytes: u64,
    bloat_total_bytes: u64,
    timestamp: String,
    text: String,
    content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedUrl {
    is_https: bool,
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
}

pub fn validate_webhook_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    parse_http_url(trimmed)?;
    Ok(trimmed.to_string())
}

fn parse_http_url(raw: &str) -> Result<ParsedUrl, String> {
    if raw.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err("invalid webhook URL: contains whitespace or control characters".to_string());
    }

    let (is_https, default_port, rest) = if let Some(r) = raw.strip_prefix("https://") {
        (true, 443u16, r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        (false, 80u16, r)
    } else {
        return Err("webhook URL must start with http:// or https://".to_string());
    };

    let (authority, path_and_query) = match rest.find(['/', '?', '#']) {
        Some(idx) => {
            let (auth, tail) = rest.split_at(idx);
            let pq = if tail.starts_with('?') {
                format!("/{tail}")
            } else if tail.starts_with('#') {
                "/".to_string()
            } else {
                tail.to_string()
            };
            (auth, pq)
        }
        None => (rest, "/".to_string()),
    };

    if authority.is_empty() {
        return Err("webhook URL must include a hostname".to_string());
    }
    if authority.contains('@') {
        return Err("webhook URL must not contain userinfo".to_string());
    }

    let (host, port) = if authority.starts_with('[') {
        let Some(end_bracket) = authority.find(']') else {
            return Err("invalid IPv6 host in webhook URL".to_string());
        };
        let host = &authority[1..end_bracket];
        if host.is_empty() {
            return Err("webhook URL must include a hostname".to_string());
        }
        let after = &authority[end_bracket + 1..];
        let port = if after.is_empty() {
            default_port
        } else if let Some(p_str) = after.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| "invalid port in webhook URL".to_string())?
        } else {
            return Err("invalid host authority in webhook URL".to_string());
        };
        (host.to_string(), port)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        if h.is_empty() {
            return Err("webhook URL must include a hostname".to_string());
        }
        if h.contains(':') {
            return Err("invalid IPv6 host in webhook URL (must be bracketed)".to_string());
        }
        let port = p_str
            .parse::<u16>()
            .map_err(|_| "invalid port in webhook URL".to_string())?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), default_port)
    };

    let path_and_query = match path_and_query.split_once('#') {
        Some((before, _)) => {
            if before.is_empty() {
                "/".to_string()
            } else {
                before.to_string()
            }
        }
        None => path_and_query,
    };

    Ok(ParsedUrl {
        is_https,
        host,
        port,
        host_header: authority.to_string(),
        path_and_query,
    })
}

pub fn evaluate(
    cfg: &AlertConfig,
    snap: &ScanSnapshot,
    prev: Option<&SnapshotSummary>,
) -> (Vec<String>, f64, i64) {
    if cfg.webhook_url.trim().is_empty() {
        return (Vec::new(), 0.0, 0);
    }

    let mut reasons = Vec::new();
    let mut vol_pct = 0.0;
    let mut growth_bytes = 0i64;

    if let Some(ref vol) = snap.volume_info {
        vol_pct = vol.percent_used;
        if cfg.volume_percent_threshold > 0 && vol_pct >= f64::from(cfg.volume_percent_threshold) {
            reasons.push(format!(
                "volume usage {vol_pct:.1}% reached {}% threshold",
                cfg.volume_percent_threshold
            ));
        }
    }

    if let Some(prev_snap) = prev {
        growth_bytes = (snap.total_bytes as i128 - prev_snap.total_bytes as i128)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        let threshold_bytes = i64::from(cfg.growth_gb_threshold) * 1024 * 1024 * 1024;
        if cfg.growth_gb_threshold > 0 && growth_bytes >= threshold_bytes {
            reasons.push(format!(
                "grew by {} since previous scan (threshold {} GB)",
                format_bytes(growth_bytes),
                cfg.growth_gb_threshold
            ));
        }
    }

    (reasons, vol_pct, growth_bytes)
}

pub async fn evaluate_and_send_with_local_policy(
    cfg: &AlertConfig,
    snap: &ScanSnapshot,
    prev: Option<&SnapshotSummary>,
    allow_local_webhooks: bool,
) -> Result<bool, String> {
    let (reasons, vol_pct, growth_bytes) = evaluate(cfg, snap, prev);
    if reasons.is_empty() {
        return Ok(false);
    }
    let msg = format!(
        "SynDirStat alert for {}: {} (total scanned: {}).",
        snap.root_path,
        reasons.join("; "),
        format_bytes(snap.total_bytes as i64)
    );
    let payload = AlertPayload {
        event: "storage_threshold".to_string(),
        app: "SynDirStat".to_string(),
        path: snap.root_path.clone(),
        reasons,
        volume_percent: vol_pct,
        growth_bytes,
        total_bytes: snap.total_bytes,
        timestamp: now_rfc3339(),
        text: msg.clone(),
        content: msg,
    };
    post_json_with_local_policy(&cfg.webhook_url, &payload, allow_local_webhooks).await?;
    Ok(true)
}

pub async fn send_test_with_local_policy(
    raw_url: &str,
    allow_local_webhooks: bool,
) -> Result<(), String> {
    let clean = validate_webhook_url(raw_url)?;
    if clean.is_empty() {
        return Err("webhook URL is required".to_string());
    }
    let msg = "SynDirStat test alert: webhook delivery is configured and reachable.".to_string();
    let payload = AlertPayload {
        event: "test".to_string(),
        app: "SynDirStat".to_string(),
        path: String::new(),
        reasons: Vec::new(),
        volume_percent: 0.0,
        growth_bytes: 0,
        total_bytes: 0,
        timestamp: now_rfc3339(),
        text: msg.clone(),
        content: msg,
    };
    post_json_with_local_policy(&clean, &payload, allow_local_webhooks).await
}

#[allow(clippy::too_many_arguments)]
pub async fn send_dedupe_digest_with_local_policy(
    webhook_url: &str,
    root_path: &str,
    mode: DedupeMode,
    groups_count: usize,
    physical_reclaimable_bytes: u64,
    bloat_total_bytes: u64,
    allow_local: bool,
) -> Result<(), String> {
    let clean = validate_webhook_url(webhook_url)?;
    if clean.is_empty() {
        return Err("webhook URL is required".to_string());
    }
    let mode_label = match mode {
        DedupeMode::Exact => "exact",
        DedupeMode::Image => "image",
        DedupeMode::Video => "video",
        DedupeMode::Archive => "archive",
    };
    let msg = format!(
        "SynDirStat scheduled {mode_label} dedupe digest for {root_path}: {groups_count} duplicate group(s), {} physical reclaimable (bloat: {}).",
        format_bytes(physical_reclaimable_bytes.min(i64::MAX as u64) as i64),
        format_bytes(bloat_total_bytes.min(i64::MAX as u64) as i64),
    );
    let payload = DedupeDigestPayload {
        event: "scheduled_dedupe_digest".to_string(),
        app: "SynDirStat".to_string(),
        root_path: root_path.to_string(),
        mode,
        groups_count,
        physical_reclaimable_bytes,
        bloat_total_bytes,
        timestamp: now_rfc3339(),
        text: msg.clone(),
        content: msg,
    };
    post_serializable_with_local_policy(&clean, &payload, allow_local).await
}

fn tls_client_config() -> Result<Arc<ClientConfig>, String> {
    static TLS_CFG: OnceLock<Result<Arc<ClientConfig>, String>> = OnceLock::new();
    TLS_CFG
        .get_or_init(|| {
            let mut root_store = rustls::RootCertStore::empty();
            let native = rustls_native_certs::load_native_certs();
            for cert in native.certs {
                let _ = root_store.add(cert);
            }
            if root_store.is_empty() {
                return Err("no system TLS root certificates available".to_string());
            }
            let provider = Arc::new(rustls_rustcrypto::provider());
            let cfg = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| format!("TLS protocol config failed: {e}"))?
                .with_root_certificates(root_store)
                .with_no_client_auth();
            Ok(Arc::new(cfg))
        })
        .clone()
}

pub async fn post_json_with_local_policy(
    target_url: &str,
    payload: &AlertPayload,
    allow_local_webhooks: bool,
) -> Result<(), String> {
    post_serializable_with_local_policy(target_url, payload, allow_local_webhooks).await
}

async fn post_serializable_with_local_policy<T: Serialize + ?Sized>(
    target_url: &str,
    payload: &T,
    allow_local_webhooks: bool,
) -> Result<(), String> {
    let parsed = parse_http_url(target_url.trim())?;
    let body = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let req_head = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nUser-Agent: SynDirStat/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        parsed.path_and_query,
        parsed.host_header,
        env!("CARGO_PKG_VERSION"),
        body.len()
    );

    tokio::time::timeout(WEBHOOK_TIMEOUT, async {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((parsed.host.as_str(), parsed.port))
            .await
            .map_err(|e| format!("webhook DNS resolution failed: {e}"))?
            .collect();
        if addrs.is_empty() {
            return Err("webhook hostname resolved to no addresses".to_string());
        }
        if !allow_local_webhooks {
            for addr in &addrs {
                if is_blocked_webhook_ip(addr.ip()) {
                    return Err(format!(
                        "webhook target IP {} is blocked (set SYNDIRSTAT_ALLOW_LOCAL_WEBHOOKS=1 to allow local addresses)",
                        addr.ip()
                    ));
                }
            }
        }
        let tcp = TcpStream::connect(addrs.as_slice())
            .await
            .map_err(|e| format!("webhook connect failed: {e}"))?;

        let raw_resp = if parsed.is_https {
            let cfg = tls_client_config()?;
            let connector = TlsConnector::from(cfg);
            let server_name = ServerName::try_from(parsed.host.clone())
                .map_err(|_| format!("invalid TLS server name: {}", parsed.host))?;
            let mut stream = connector
                .connect(server_name, tcp)
                .await
                .map_err(|e| format!("TLS handshake failed: {e}"))?;
            stream
                .write_all(req_head.as_bytes())
                .await
                .map_err(|e| format!("webhook write failed: {e}"))?;
            stream
                .write_all(&body)
                .await
                .map_err(|e| format!("webhook write failed: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("webhook flush failed: {e}"))?;
            read_http_response(&mut stream).await?
        } else {
            let mut stream = tcp;
            stream
                .write_all(req_head.as_bytes())
                .await
                .map_err(|e| format!("webhook write failed: {e}"))?;
            stream
                .write_all(&body)
                .await
                .map_err(|e| format!("webhook write failed: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("webhook flush failed: {e}"))?;
            read_http_response(&mut stream).await?
        };

        parse_http_status(&raw_resp)
    })
    .await
    .map_err(|_| "webhook request timed out".to_string())?
}

async fn read_http_response<S: AsyncReadExt + Unpin>(stream: &mut S) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(1024);
    let mut limited = stream.take(MAX_RESPONSE_BYTES);
    limited
        .read_to_end(&mut buf)
        .await
        .map_err(|e| format!("webhook read failed: {e}"))?;
    Ok(buf)
}

fn parse_http_status(raw: &[u8]) -> Result<(), String> {
    let text = String::from_utf8_lossy(raw);
    let status_line = text
        .lines()
        .next()
        .ok_or_else(|| "empty HTTP response from webhook".to_string())?;
    let mut parts = status_line.split_ascii_whitespace();
    let _proto = parts.next();
    let code_str = parts
        .next()
        .ok_or_else(|| format!("malformed HTTP status line: {status_line}"))?;
    let status: u16 = code_str
        .parse()
        .map_err(|_| format!("invalid HTTP status code: {code_str}"))?;

    if (200..300).contains(&status) {
        return Ok(());
    }

    Err(format!("webhook returned HTTP {status}"))
}

fn format_bytes(b: i64) -> String {
    const UNIT: i64 = 1024;
    if b < UNIT {
        return format!("{b} B");
    }
    let mut div = UNIT;
    let mut exp = 0usize;
    let mut n = b / UNIT;
    while n >= UNIT && exp < 4 {
        div *= UNIT;
        exp += 1;
        n /= UNIT;
    }
    let suffix = b"KMGTPE"[exp] as char;
    format!("{:.1} {suffix}B", b as f64 / div as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_http_and_https_urls() {
        assert_eq!(validate_webhook_url("   ").unwrap(), "");
        assert!(validate_webhook_url("ftp://example.com").is_err());
        assert!(validate_webhook_url("https://").is_err());
        assert_eq!(
            validate_webhook_url(" https://hooks.slack.com/services/a/b ").unwrap(),
            "https://hooks.slack.com/services/a/b"
        );
    }

    #[test]
    fn evaluates_volume_and_growth_thresholds() {
        let cfg = AlertConfig {
            webhook_url: "http://127.0.0.1:9999/hook".to_string(),
            volume_percent_threshold: 80,
            growth_gb_threshold: 2,
        };
        let mut snap = ScanSnapshot {
            id: "s2".into(),
            created_at: String::new(),
            volume_path: "/volume1".into(),
            root_path: "/volume1/media".into(),
            total_bytes: 5 * 1024 * 1024 * 1024,
            total_allocated: 5 * 1024 * 1024 * 1024,
            total_files: 10,
            total_dirs: 2,
            duration_secs: 0.1,
            recycle_bytes: 0,
            syno_meta_bytes: 0,
            hardlink_saved_bytes: 0,
            inaccessible_dirs: 0,
            access_errors: Vec::new(),
            extensions: Vec::new(),
            volume_info: Some(syndirstat_core::models::VolumeInfo {
                id: "v1".into(),
                name: "Volume 1".into(),
                mount_path: "/volume1".into(),
                total_bytes: 100,
                used_bytes: 85,
                free_bytes: 15,
                percent_used: 85.0,
                filesystem_type: "btrfs".into(),
                is_synology: true,
                shares: Vec::new(),
            }),
            btrfs_info: None,
            bloat_report: Default::default(),
            tree: Default::default(),
        };
        let prev = SnapshotSummary {
            id: "s1".into(),
            created_at: String::new(),
            volume_path: "/volume1".into(),
            root_path: "/volume1/media".into(),
            total_bytes: 1024 * 1024 * 1024,
            total_allocated: 1024 * 1024 * 1024,
            total_files: 5,
            total_dirs: 1,
            duration_secs: 0.1,
            top_children: Vec::new(),
        };
        let (reasons, pct, growth) = evaluate(&cfg, &snap, Some(&prev));
        assert_eq!(reasons.len(), 2);
        assert_eq!(pct, 85.0);
        assert_eq!(growth, 4 * 1024 * 1024 * 1024);

        snap.volume_info = None;
        let (reasons2, _, _) = evaluate(&cfg, &snap, None);
        assert!(reasons2.is_empty());
    }

    #[test]
    fn parses_ipv6_literals_and_strips_fragments() {
        let p1 = parse_http_url("http://[::1]:8080/hook?a=1#frag").unwrap();
        assert_eq!(p1.host, "::1");
        assert_eq!(p1.port, 8080);
        assert_eq!(p1.host_header, "[::1]:8080");
        assert_eq!(p1.path_and_query, "/hook?a=1");

        let p2 = parse_http_url("https://[::1]#only-frag").unwrap();
        assert!(p2.is_https);
        assert_eq!(p2.host, "::1");
        assert_eq!(p2.port, 443);
        assert_eq!(p2.host_header, "[::1]");
        assert_eq!(p2.path_and_query, "/");

        let p3 = parse_http_url("http://example.com?q=1#sec").unwrap();
        assert_eq!(p3.path_and_query, "/?q=1");

        assert!(parse_http_url("http://::1/hook").is_err());
    }

    #[tokio::test]
    async fn read_http_response_is_bounded_and_ipv6_post_succeeds() {
        let oversized = vec![b'x'; 256 * 1024];
        let mut cursor = std::io::Cursor::new(oversized);
        let read_back = read_http_response(&mut cursor).await.unwrap();
        assert_eq!(read_back.len(), MAX_RESPONSE_BYTES as usize);

        if let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await {
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 1024];
                let mut header_end: Option<usize> = None;
                let mut content_len: usize = 0;

                loop {
                    match sock.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none()
                                && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                let end = pos + 4;
                                header_end = Some(end);
                                let headers = String::from_utf8_lossy(&req_buf[..end]);
                                for line in headers.lines() {
                                    if let Some((k, v)) = line.split_once(':')
                                        && k.trim().eq_ignore_ascii_case("content-length")
                                    {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            if let Some(end) = header_end
                                && req_buf.len() >= end + content_len
                            {
                                break;
                            }
                        }
                    }
                }

                if let Err(err) = sock
                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                    .await
                    && !matches!(
                        err.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    )
                {
                    panic!("unexpected mock server write error: {err}");
                }
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            });
            let url = format!("http://{addr}/hook#frag");
            let blocked = send_test_with_local_policy(&url, false).await;
            assert!(
                blocked.is_err(),
                "loopback webhook must be blocked by default"
            );
            assert!(
                blocked.unwrap_err().contains("blocked"),
                "error should explain SSRF IP block"
            );
            send_test_with_local_policy(&url, true).await.unwrap();
            srv.await.unwrap();
        }
    }

    #[tokio::test]
    async fn dedupe_digest_enforces_ssrf_and_posts_expected_payload() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/digest");

        let blocked = send_dedupe_digest_with_local_policy(
            &url,
            "/volume1/media",
            DedupeMode::Image,
            3,
            1024 * 1024,
            4096,
            false,
        )
        .await;
        assert!(blocked.unwrap_err().contains("blocked"));

        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req_buf = Vec::with_capacity(4096);
            let mut tmp = [0u8; 1024];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = sock.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if header_end.is_none()
                    && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers = String::from_utf8_lossy(&req_buf[..end]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && req_buf.len() >= end + content_len
                {
                    let body: serde_json::Value =
                        serde_json::from_slice(&req_buf[end..end + content_len]).unwrap();
                    assert_eq!(body["event"], "scheduled_dedupe_digest");
                    assert_eq!(body["app"], "SynDirStat");
                    assert_eq!(body["root_path"], "/volume1/media");
                    assert_eq!(body["mode"], "image");
                    assert_eq!(body["groups_count"], 3);
                    assert_eq!(body["physical_reclaimable_bytes"], 1024 * 1024);
                    assert_eq!(body["bloat_total_bytes"], 4096);
                    break;
                }
            }
            let _ = sock
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await;
            let _ = sock.shutdown().await;
        });

        send_dedupe_digest_with_local_policy(
            &url,
            "/volume1/media",
            DedupeMode::Image,
            3,
            1024 * 1024,
            4096,
            true,
        )
        .await
        .unwrap();
        srv.await.unwrap();
    }

    #[test]
    fn ssrf_ip_filter_blocks_local_link_local_multicast_and_unspecified() {
        use std::net::{Ipv4Addr, Ipv6Addr};

        assert!(is_blocked_webhook_ip(IpAddr::V4(Ipv4Addr::new(
            127, 0, 0, 1
        ))));
        assert!(is_blocked_webhook_ip(IpAddr::V4(Ipv4Addr::new(
            127, 1, 2, 3
        ))));
        assert!(is_blocked_webhook_ip(IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(is_blocked_webhook_ip(IpAddr::V4(Ipv4Addr::new(
            224, 0, 0, 1
        ))));
        assert!(is_blocked_webhook_ip(IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0))));
        assert!(is_blocked_webhook_ip(IpAddr::V4(Ipv4Addr::new(
            0, 10, 20, 30
        ))));

        assert!(is_blocked_webhook_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(is_blocked_webhook_ip(IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
        assert!(is_blocked_webhook_ip(IpAddr::V6(
            "fe80::1".parse().unwrap()
        )));
        assert!(is_blocked_webhook_ip(IpAddr::V6(
            "ff02::1".parse().unwrap()
        )));
        assert!(is_blocked_webhook_ip(IpAddr::V6(
            "::ffff:127.0.0.1".parse().unwrap()
        )));
        assert!(is_blocked_webhook_ip(IpAddr::V6(
            "::ffff:169.254.169.254".parse().unwrap()
        )));

        assert!(!is_blocked_webhook_ip(IpAddr::V4(Ipv4Addr::new(
            93, 184, 216, 34
        ))));
        assert!(!is_blocked_webhook_ip(IpAddr::V6(
            "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()
        )));
    }

    #[test]
    fn parse_http_status_does_not_echo_response_body() {
        let raw = b"HTTP/1.1 500 Internal Server Error\r\n\r\nSECRET_INTERNAL_TOKEN_LEAK";
        let err = parse_http_status(raw).unwrap_err();
        assert_eq!(err, "webhook returned HTTP 500");
        assert!(!err.contains("SECRET_INTERNAL_TOKEN_LEAK"));
    }
}

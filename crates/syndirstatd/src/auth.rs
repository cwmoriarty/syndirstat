use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue, Request, header};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use syndirstat_core::db::Database;
use syndirstat_core::models::now_unix_secs;

type HmacSha256 = Hmac<Sha256>;

const AUTH_KV_KEY: &str = "access_auth";
const SESSION_SECRET_KEY: &str = "session_secret";
pub const SESSION_COOKIE: &str = "sds_session";
const SESSION_TTL_SECS: i64 = 30 * 24 * 3600;
const PBKDF2_ITERATIONS: u32 = 100_000;
pub const MIN_PASSWORD_LEN: usize = 6;
const MAX_FAILURES: u32 = 8;
const LOCKOUT_DURATION: Duration = Duration::from_secs(60);
const FAIL_PRUNE_THRESHOLD: usize = 256;
const MAX_FAIL_ENTRIES: usize = 4096;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAuth {
    salt: String,
    hash: String,
    iterations: u32,
}

#[derive(Debug)]
struct FailState {
    count: u32,
    until: Option<Instant>,
    last_seen: Instant,
}

impl Default for FailState {
    fn default() -> Self {
        Self {
            count: 0,
            until: None,
            last_seen: Instant::now(),
        }
    }
}

pub struct AuthManager {
    db: Option<Arc<Database>>,
    cred: RwLock<Option<StoredAuth>>,
    secret: RwLock<Vec<u8>>,
    fails: Mutex<HashMap<String, FailState>>,
}

impl AuthManager {
    pub fn new(db: Option<Arc<Database>>) -> Self {
        let mut cred = None;
        let mut secret = None;

        if let Some(ref database) = db {
            if let Ok(Some(raw)) = database.get_kv(AUTH_KV_KEY)
                && let Ok(parsed) = serde_json::from_str::<StoredAuth>(&raw)
                && !parsed.hash.is_empty()
                && !parsed.salt.is_empty()
            {
                cred = Some(parsed);
            }
            if let Ok(Some(raw_secret)) = database.get_kv(SESSION_SECRET_KEY)
                && let Some(sec) = hex_decode(&raw_secret)
                && sec.len() >= 32
            {
                secret = Some(sec);
            }
        }

        let secret = match secret {
            Some(s) => s,
            None => {
                let s = random_bytes(32);
                if let Some(ref database) = db {
                    let _ = database.set_kv(SESSION_SECRET_KEY, &hex_encode(&s));
                }
                s
            }
        };

        Self {
            db,
            cred: RwLock::new(cred),
            secret: RwLock::new(secret),
            fails: Mutex::new(HashMap::new()),
        }
    }

    pub fn enabled(&self) -> bool {
        self.cred.read().expect("auth cred lock poisoned").is_some()
    }

    pub fn verify(&self, password: &str) -> bool {
        let guard = self.cred.read().expect("auth cred lock poisoned");
        let Some(ref cred) = *guard else {
            return false;
        };
        let (Some(salt), Some(want)) = (hex_decode(&cred.salt), hex_decode(&cred.hash)) else {
            return false;
        };
        let iter = if cred.iterations == 0 {
            PBKDF2_ITERATIONS
        } else {
            cred.iterations
        };
        let got = derive_pbkdf2(password, &salt, iter);
        got.len() == want.len() && bool::from(got.ct_eq(&want))
    }

    pub async fn verify_async(self: &Arc<Self>, password: String) -> Result<bool, String> {
        let auth = Arc::clone(self);
        tokio::task::spawn_blocking(move || auth.verify(&password))
            .await
            .map_err(|e| e.to_string())
    }

    pub fn set_password(&self, password: &str) -> Result<(), String> {
        if password.is_empty() {
            if let Some(ref db) = self.db {
                db.delete_kv(AUTH_KV_KEY).map_err(|e| e.to_string())?;
            }
            *self.cred.write().expect("auth cred lock poisoned") = None;
            self.rotate_secret();
            return Ok(());
        }

        let salt = random_bytes(16);
        let derived = derive_pbkdf2(password, &salt, PBKDF2_ITERATIONS);
        let stored = StoredAuth {
            salt: hex_encode(&salt),
            hash: hex_encode(&derived),
            iterations: PBKDF2_ITERATIONS,
        };
        if let Some(ref db) = self.db {
            let raw = serde_json::to_string(&stored).map_err(|e| e.to_string())?;
            db.set_kv(AUTH_KV_KEY, &raw).map_err(|e| e.to_string())?;
        }
        *self.cred.write().expect("auth cred lock poisoned") = Some(stored);
        self.rotate_secret();
        Ok(())
    }

    pub async fn set_password_async(self: &Arc<Self>, password: String) -> Result<(), String> {
        let auth = Arc::clone(self);
        tokio::task::spawn_blocking(move || auth.set_password(&password))
            .await
            .map_err(|e| e.to_string())?
    }

    fn rotate_secret(&self) {
        let next = random_bytes(32);
        if let Some(ref db) = self.db {
            let _ = db.set_kv(SESSION_SECRET_KEY, &hex_encode(&next));
        }
        *self.secret.write().expect("auth secret lock poisoned") = next;
    }

    pub fn revoke_sessions(&self) {
        self.rotate_secret();
    }

    fn sign(&self, payload: &str) -> String {
        let sec = self.secret.read().expect("auth secret lock poisoned");
        let mut mac = HmacSha256::new_from_slice(&sec).expect("HMAC accepts any key length");
        mac.update(payload.as_bytes());
        base64url_encode(&mac.finalize().into_bytes())
    }

    pub fn issue_cookie_header(&self) -> HeaderValue {
        let exp = now_unix_secs().saturating_add(SESSION_TTL_SECS);
        let payload = exp.to_string();
        let sig = self.sign(&payload);
        let val = format!(
            "{SESSION_COOKIE}={payload}.{sig}; Path=/; Max-Age={SESSION_TTL_SECS}; HttpOnly; SameSite=Strict"
        );
        HeaderValue::from_str(&val).expect("valid Set-Cookie header")
    }

    pub fn clear_cookie_header() -> HeaderValue {
        HeaderValue::from_static(
            "sds_session=; Path=/; Max-Age=0; Expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly; SameSite=Strict",
        )
    }

    pub fn is_authenticated(&self, headers: &HeaderMap) -> bool {
        let Some(token) = extract_cookie(headers, SESSION_COOKIE) else {
            return false;
        };
        let Some((payload, sig)) = token.split_once('.') else {
            return false;
        };
        let Ok(exp) = payload.parse::<i64>() else {
            return false;
        };
        if now_unix_secs() > exp {
            return false;
        }
        let expected = self.sign(payload);
        sig.len() == expected.len() && bool::from(sig.as_bytes().ct_eq(expected.as_bytes()))
    }

    pub fn allow(&self, path: &str, headers: &HeaderMap) -> bool {
        if !self.enabled() {
            return true;
        }
        if !path.starts_with("/api/") || path.starts_with("/api/auth/") || path == "/api/health" {
            return true;
        }
        self.is_authenticated(headers)
    }

    pub fn is_locked_out(&self, ip: &str) -> bool {
        let fails = self.fails.lock().expect("fails lock poisoned");
        fails
            .get(ip)
            .and_then(|f| f.until)
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn record_failure(&self, ip: &str) {
        let now = Instant::now();
        let mut fails = self.fails.lock().expect("fails lock poisoned");
        if fails.len() > FAIL_PRUNE_THRESHOLD {
            fails.retain(|_, f| match f.until {
                Some(u) => now < u,
                None => now.duration_since(f.last_seen) < LOCKOUT_DURATION,
            });
        }
        if !fails.contains_key(ip) && fails.len() >= MAX_FAIL_ENTRIES {
            fails.retain(|_, f| match f.until {
                Some(u) => now < u,
                None => now.duration_since(f.last_seen) < LOCKOUT_DURATION,
            });
            if fails.len() >= MAX_FAIL_ENTRIES
                && let Some(oldest_key) = fails
                    .iter()
                    .min_by_key(|(_, f)| f.last_seen)
                    .map(|(k, _)| k.clone())
            {
                fails.remove(&oldest_key);
            }
        }
        let entry = fails.entry(ip.to_string()).or_default();
        if entry.until.is_some_and(|u| now >= u) {
            entry.until = None;
            entry.count = 0;
        }
        entry.last_seen = now;
        entry.count = entry.count.saturating_add(1);
        if entry.count >= MAX_FAILURES {
            entry.until = Some(now + LOCKOUT_DURATION);
            entry.count = 0;
        }
    }

    pub fn clear_failures(&self, ip: &str) {
        let mut fails = self.fails.lock().expect("fails lock poisoned");
        fails.remove(ip);
    }
}

pub fn client_ip_from_request<B>(req: &Request<B>) -> String {
    if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        return addr.ip().to_string();
    }
    client_ip_from_headers(req.headers())
}

pub fn client_ip_from_headers(headers: &HeaderMap) -> String {
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(first) = xff.split(',').next()
    {
        let trimmed = first.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(real_ip) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let trimmed = real_ip.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "127.0.0.1".to_string()
}

fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for raw in headers.get_all(header::COOKIE) {
        let Ok(s) = raw.to_str() else {
            continue;
        };
        for part in s.split(';') {
            let trimmed = part.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim() == name
            {
                return Some(v.trim());
            }
        }
    }
    None
}

fn derive_pbkdf2(password: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iterations, &mut out);
    out
}

fn random_bytes(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    getrandom::fill(&mut buf).expect("OS CSPRNG unavailable");
    buf
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn base64url_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn password_lifecycle_and_secret_rotation() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::new_unchecked_for_test(dir.path()).unwrap());
        let auth = AuthManager::new(Some(Arc::clone(&db)));
        assert!(!auth.enabled());

        auth.set_password("hunter2").unwrap();
        assert!(auth.enabled());
        assert!(auth.verify("hunter2"));
        assert!(!auth.verify("wrong"));

        let cookie_val = auth
            .issue_cookie_header()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(&cookie_val).unwrap());
        assert!(auth.is_authenticated(&headers));
        assert!(auth.allow("/api/volumes", &headers));
        assert!(!auth.allow("/api/volumes", &HeaderMap::new()));
        assert!(auth.allow("/api/health", &HeaderMap::new()));

        // Rotating password invalidates existing cookie.
        auth.set_password("newpass99").unwrap();
        assert!(!auth.is_authenticated(&headers));

        // Reload from DB confirms persistence.
        let reloaded = AuthManager::new(Some(db));
        assert!(reloaded.enabled());
        assert!(reloaded.verify("newpass99"));

        reloaded.set_password("").unwrap();
        assert!(!reloaded.enabled());
    }

    #[test]
    fn brute_force_lockout_triggers_after_max_failures() {
        let auth = AuthManager::new(None);
        assert!(!auth.is_locked_out("10.0.0.5"));
        for _ in 0..MAX_FAILURES {
            auth.record_failure("10.0.0.5");
        }
        assert!(auth.is_locked_out("10.0.0.5"));
        assert!(!auth.is_locked_out("10.0.0.6"));
        auth.clear_failures("10.0.0.5");
        assert!(!auth.is_locked_out("10.0.0.5"));
    }

    #[tokio::test]
    async fn async_pbkdf2_wrappers_set_and_verify_password() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::new_unchecked_for_test(dir.path()).unwrap());
        let auth = Arc::new(AuthManager::new(Some(db)));
        auth.set_password_async("async-secret-42".to_string())
            .await
            .unwrap();
        assert!(
            auth.verify_async("async-secret-42".to_string())
                .await
                .unwrap()
        );
        assert!(!auth.verify_async("wrong".to_string()).await.unwrap());
    }

    #[test]
    fn revoke_sessions_rotates_secret_and_invalidates_cookie() {
        let dir = TempDir::new().unwrap();
        let db = Arc::new(Database::new_unchecked_for_test(dir.path()).unwrap());
        let auth = AuthManager::new(Some(db));
        auth.set_password("hunter2").unwrap();

        let cookie_val = auth
            .issue_cookie_header()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(&cookie_val).unwrap());
        assert!(auth.is_authenticated(&headers));

        auth.revoke_sessions();
        assert!(!auth.is_authenticated(&headers));
    }

    #[test]
    fn failure_map_prunes_expired_and_caps_entries() {
        let auth = AuthManager::new(None);
        {
            let mut fails = auth.fails.lock().unwrap();
            let expired = Instant::now() - Duration::from_secs(120);
            for i in 0..300 {
                fails.insert(
                    format!("10.0.0.{i}"),
                    FailState {
                        count: 1,
                        until: Some(expired),
                        last_seen: expired,
                    },
                );
            }
        }
        auth.record_failure("10.1.0.1");
        assert!(
            auth.fails.lock().unwrap().len() <= 2,
            "expired entries above threshold must be pruned"
        );

        for i in 0..(MAX_FAIL_ENTRIES + 50) {
            auth.record_failure(&format!("192.168.{}.{}", i / 256, i % 256));
        }
        assert!(
            auth.fails.lock().unwrap().len() <= MAX_FAIL_ENTRIES,
            "failure map must never exceed MAX_FAIL_ENTRIES"
        );
    }
}

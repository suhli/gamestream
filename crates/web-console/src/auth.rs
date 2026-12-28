//! Independent Web Console administrator authentication, PBKDF2-HMAC-SHA256 password hashing,
//! HttpOnly session management, CSRF protection, and sliding-window rate limiting.
//!
//! Security guarantees:
//! - Completely independent from GameStream client certificate pairing.
//! - Strictly NO hardcoded default password: first boot requires explicit admin initialization.
//! - PBKDF2-HMAC-SHA256 (100,000 iterations + 16-byte OS random salt) via `ring`.
//! - Constant-time session/CSRF token comparison.
//! - Atomic credential persistence (`0600` on Unix).
//! - Per-IP rate limiting for login attempts and sensitive operations.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::net::IpAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use ring::pbkdf2;
use serde::{Deserialize, Serialize};
use tracing::warn;

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub const SESSION_COOKIE_NAME: &str = "gs_web_session";
const PBKDF2_ITERATIONS: u32 = 100_000;
const MIN_PASSWORD_LEN: usize = 8;
const MAX_PASSWORD_LEN: usize = 128;
const MAX_ACTIVE_SESSIONS: usize = 16;

const LOGIN_WINDOW: Duration = Duration::from_secs(300);
const MAX_LOGIN_FAILURES_PER_WINDOW: usize = 8;
const SENSITIVE_WINDOW: Duration = Duration::from_secs(60);
const MAX_SENSITIVE_OPS_PER_WINDOW: usize = 12;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAdminCredentials {
    version: u8,
    username: String,
    salt_hex: String,
    hash_hex: String,
    iterations: u32,
    created_at_unix: u64,
    updated_at_unix: u64,
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub csrf_token: String,
    pub username: String,
    pub created_at: Instant,
    pub last_seen: Instant,
    pub peer_ip: IpAddr,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuthStatus {
    pub initialized: bool,
    pub authenticated: bool,
    pub username: Option<String>,
    pub csrf_token: Option<String>,
    pub session_ttl_secs: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("administrator account is already initialized")]
    AlreadyInitialized,
    #[error("administrator account is not initialized yet")]
    NotInitialized,
    #[error("invalid username or password")]
    InvalidCredentials,
    #[error("validation error: {0}")]
    Validation(String),
    #[error("too many requests; retry after {retry_after_secs}s")]
    RateLimited { retry_after_secs: u64 },
    #[error("storage error: {0}")]
    Storage(String),
}

struct AuthInner {
    creds: Option<StoredAdminCredentials>,
    sessions: HashMap<String, SessionInfo>,
    login_failures: HashMap<IpAddr, VecDeque<Instant>>,
    sensitive_ops: HashMap<IpAddr, VecDeque<Instant>>,
}

/// Thread-safe Web Console authentication & session manager.
pub struct AuthManager {
    creds_path: PathBuf,
    session_ttl: Duration,
    inner: Mutex<AuthInner>,
}

impl AuthManager {
    pub fn load_or_create(data_dir: &Path, session_ttl: Duration) -> Result<Self, String> {
        fs::create_dir_all(data_dir).map_err(|e| format!("create auth data_dir: {e}"))?;
        let creds_path = data_dir.join("web_auth.json");
        let creds = if creds_path.exists() {
            let text = fs::read_to_string(&creds_path)
                .map_err(|e| format!("read {}: {e}", creds_path.display()))?;
            if text.trim().is_empty() {
                warn!(
                    path = %creds_path.display(),
                    "web_auth.json is empty (likely unclean power cut); resetting to uninitialized setup state"
                );
                let _ = fs::remove_file(&creds_path);
                None
            } else {
                match serde_json::from_str::<StoredAdminCredentials>(&text) {
                    Ok(parsed) => Some(parsed),
                    Err(e) => {
                        let backup = creds_path.with_extension("json.corrupt");
                        let _ = fs::rename(&creds_path, &backup);
                        warn!(
                            path = %creds_path.display(),
                            backup = %backup.display(),
                            error = %e,
                            "web_auth.json is corrupt; quarantined and reset to uninitialized setup state"
                        );
                        None
                    }
                }
            }
        } else {
            None
        };

        Ok(Self {
            creds_path,
            session_ttl: session_ttl.max(Duration::from_secs(300)),
            inner: Mutex::new(AuthInner {
                creds,
                sessions: HashMap::new(),
                login_failures: HashMap::new(),
                sensitive_ops: HashMap::new(),
            }),
        })
    }

    pub fn is_initialized(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.creds.is_some())
            .unwrap_or(false)
    }

    /// First-time administrator setup (rejected once initialized).
    pub fn setup_admin(
        &self,
        username: &str,
        password: &str,
        peer_ip: IpAddr,
    ) -> Result<SessionInfo, AuthError> {
        let clean_user = validate_username(username)?;
        validate_password(password)?;

        let mut guard = self.inner.lock().unwrap();
        if guard.creds.is_some() {
            return Err(AuthError::AlreadyInitialized);
        }

        let creds = create_credentials(&clean_user, password);
        persist_credentials(&self.creds_path, &creds)?;
        guard.creds = Some(creds);

        let session = create_session(&clean_user, peer_ip);
        insert_session(&mut guard.sessions, session.clone(), self.session_ttl);
        Ok(session)
    }

    /// Authenticate with username and password (rate-limited per peer IP).
    pub fn login(
        &self,
        username: &str,
        password: &str,
        peer_ip: IpAddr,
    ) -> Result<SessionInfo, AuthError> {
        let mut guard = self.inner.lock().unwrap();
        check_rate_limit(
            &mut guard.login_failures,
            peer_ip,
            LOGIN_WINDOW,
            MAX_LOGIN_FAILURES_PER_WINDOW,
        )?;

        let (stored_user, pass_ok) = match guard.creds.as_ref() {
            Some(creds) => (creds.username.clone(), verify_password(creds, password)),
            None => return Err(AuthError::NotInitialized),
        };

        let user_ok = ct_eq(stored_user.as_bytes(), username.trim().as_bytes());

        if !user_ok || !pass_ok {
            record_hit(&mut guard.login_failures, peer_ip, LOGIN_WINDOW);
            return Err(AuthError::InvalidCredentials);
        }

        guard.login_failures.remove(&peer_ip);
        let session = create_session(&stored_user, peer_ip);
        insert_session(&mut guard.sessions, session.clone(), self.session_ttl);
        Ok(session)
    }

    /// Change admin password and invalidate all other sessions.
    pub fn change_password(
        &self,
        current_session_id: &str,
        current_password: &str,
        new_password: &str,
    ) -> Result<(), AuthError> {
        validate_password(new_password)?;
        let mut guard = self.inner.lock().unwrap();
        let Some(existing) = guard.creds.as_ref() else {
            return Err(AuthError::NotInitialized);
        };
        if !verify_password(existing, current_password) {
            return Err(AuthError::InvalidCredentials);
        }

        let mut updated = create_credentials(&existing.username, new_password);
        updated.created_at_unix = existing.created_at_unix;
        persist_credentials(&self.creds_path, &updated)?;
        guard.creds = Some(updated);

        // Revoke all sessions except the caller's active session
        guard.sessions.retain(|sid, _| sid == current_session_id);
        Ok(())
    }

    /// Verify a session cookie token, returning active [`SessionInfo`] and refreshing `last_seen`.
    pub fn verify_session(&self, session_id: &str) -> Option<SessionInfo> {
        if session_id.len() < 32 {
            return None;
        }
        let mut guard = self.inner.lock().unwrap();
        let now = Instant::now();
        guard
            .sessions
            .retain(|_, s| now.duration_since(s.last_seen) < self.session_ttl);

        // Constant-time lookup across bounded session map (<= 16 entries)
        let matched_key = guard
            .sessions
            .keys()
            .find(|k| ct_eq(k.as_bytes(), session_id.as_bytes()))
            .cloned()?;

        let sess = guard.sessions.get_mut(&matched_key)?;
        sess.last_seen = now;
        Some(sess.clone())
    }

    /// Verify CSRF token matches the session's bound CSRF token in constant time.
    pub fn verify_csrf(&self, session: &SessionInfo, header_token: Option<&str>) -> bool {
        let Some(token) = header_token else {
            return false;
        };
        ct_eq(session.csrf_token.as_bytes(), token.as_bytes())
    }

    pub fn logout(&self, session_id: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.sessions.remove(session_id);
        }
    }

    /// Rate-limit sensitive operations (restart, reboot, config write, unpair-all).
    pub fn check_sensitive_rate_limit(&self, peer_ip: IpAddr) -> Result<(), AuthError> {
        let mut guard = self.inner.lock().unwrap();
        check_rate_limit(
            &mut guard.sensitive_ops,
            peer_ip,
            SENSITIVE_WINDOW,
            MAX_SENSITIVE_OPS_PER_WINDOW,
        )?;
        record_hit(&mut guard.sensitive_ops, peer_ip, SENSITIVE_WINDOW);
        Ok(())
    }

    pub fn status(&self, session: Option<&SessionInfo>) -> AuthStatus {
        let initialized = self.is_initialized();
        match session {
            Some(s) => AuthStatus {
                initialized,
                authenticated: true,
                username: Some(s.username.clone()),
                csrf_token: Some(s.csrf_token.clone()),
                session_ttl_secs: self.session_ttl.as_secs(),
            },
            None => AuthStatus {
                initialized,
                authenticated: false,
                username: None,
                csrf_token: None,
                session_ttl_secs: self.session_ttl.as_secs(),
            },
        }
    }

    pub fn build_session_cookie(&self, session_id: &str, secure: bool) -> String {
        let sec = if secure { "; Secure" } else { "" };
        format!(
            "{}={}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}{}",
            SESSION_COOKIE_NAME,
            session_id,
            self.session_ttl.as_secs(),
            sec
        )
    }

    pub fn build_clear_cookie(&self, secure: bool) -> String {
        let sec = if secure { "; Secure" } else { "" };
        format!(
            "{}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{}",
            SESSION_COOKIE_NAME, sec
        )
    }
}

fn validate_username(raw: &str) -> Result<String, AuthError> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 || trimmed.len() > 32 {
        return Err(AuthError::Validation(
            "username must be 2..=32 characters".into(),
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err(AuthError::Validation(
            "username may only contain ASCII letters, digits, '_', '-', '.'".into(),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_password(password: &str) -> Result<(), AuthError> {
    if password.len() < MIN_PASSWORD_LEN {
        return Err(AuthError::Validation(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    if password.len() > MAX_PASSWORD_LEN {
        return Err(AuthError::Validation(format!(
            "password must be at most {MAX_PASSWORD_LEN} characters"
        )));
    }
    Ok(())
}

fn create_credentials(username: &str, password: &str) -> StoredAdminCredentials {
    let mut salt = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let mut derived = [0u8; 32];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(PBKDF2_ITERATIONS).unwrap(),
        &salt,
        password.as_bytes(),
        &mut derived,
    );
    let now = now_unix_secs();
    StoredAdminCredentials {
        version: 1,
        username: username.to_string(),
        salt_hex: hex::encode(salt),
        hash_hex: hex::encode(derived),
        iterations: PBKDF2_ITERATIONS,
        created_at_unix: now,
        updated_at_unix: now,
    }
}

fn verify_password(creds: &StoredAdminCredentials, password: &str) -> bool {
    let Ok(salt) = hex::decode(&creds.salt_hex) else {
        return false;
    };
    let Ok(expected) = hex::decode(&creds.hash_hex) else {
        return false;
    };
    let Some(iters) = NonZeroU32::new(creds.iterations.max(10_000)) else {
        return false;
    };
    pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        &salt,
        password.as_bytes(),
        &expected,
    )
    .is_ok()
}

fn persist_credentials(path: &Path, creds: &StoredAdminCredentials) -> Result<(), AuthError> {
    let json = serde_json::to_string_pretty(creds)
        .map_err(|e| AuthError::Storage(format!("serialize credentials: {e}")))?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = File::create(&tmp)
            .map_err(|e| AuthError::Storage(format!("create temp auth file: {e}")))?;
        f.write_all(json.as_bytes())
            .map_err(|e| AuthError::Storage(format!("write temp auth file: {e}")))?;
        // Flush data to eMMC before rename so sudden USB/dock power cuts never leave a 0-byte file
        f.sync_all()
            .map_err(|e| AuthError::Storage(format!("fsync temp auth file: {e}")))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| AuthError::Storage(format!("atomic rename auth: {e}")))?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

fn create_session(username: &str, peer_ip: IpAddr) -> SessionInfo {
    let mut sid = [0u8; 32];
    let mut csrf = [0u8; 32];
    let mut rng = rand::rngs::OsRng;
    rng.fill_bytes(&mut sid);
    rng.fill_bytes(&mut csrf);
    let now = Instant::now();
    SessionInfo {
        session_id: hex::encode(sid),
        csrf_token: hex::encode(csrf),
        username: username.to_string(),
        created_at: now,
        last_seen: now,
        peer_ip,
    }
}

fn insert_session(
    sessions: &mut HashMap<String, SessionInfo>,
    session: SessionInfo,
    ttl: Duration,
) {
    let now = Instant::now();
    sessions.retain(|_, s| now.duration_since(s.last_seen) < ttl);
    while sessions.len() >= MAX_ACTIVE_SESSIONS {
        if let Some(oldest_key) = sessions
            .iter()
            .min_by_key(|(_, s)| s.last_seen)
            .map(|(k, _)| k.clone())
        {
            sessions.remove(&oldest_key);
        } else {
            break;
        }
    }
    sessions.insert(session.session_id.clone(), session);
}

fn check_rate_limit(
    buckets: &mut HashMap<IpAddr, VecDeque<Instant>>,
    ip: IpAddr,
    window: Duration,
    limit: usize,
) -> Result<(), AuthError> {
    let now = Instant::now();
    if let Some(q) = buckets.get_mut(&ip) {
        while q.front().is_some_and(|t| now.duration_since(*t) >= window) {
            q.pop_front();
        }
        if q.len() >= limit {
            let oldest = q.front().copied().unwrap_or(now);
            let retry_after = window
                .saturating_sub(now.duration_since(oldest))
                .as_secs()
                .max(1);
            return Err(AuthError::RateLimited {
                retry_after_secs: retry_after,
            });
        }
    }
    Ok(())
}

fn record_hit(buckets: &mut HashMap<IpAddr, VecDeque<Instant>>, ip: IpAddr, window: Duration) {
    let now = Instant::now();
    if buckets.len() > 256 && !buckets.contains_key(&ip) {
        buckets.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < window));
    }
    let q = buckets.entry(ip).or_default();
    q.push_back(now);
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn setup_login_csrf_rate_limit_and_password_change() {
        let dir = std::env::temp_dir().join(format!("gs-web-auth-{}", uuid::Uuid::new_v4()));
        let auth = AuthManager::load_or_create(&dir, Duration::from_secs(3600)).unwrap();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);

        assert!(!auth.is_initialized());
        assert!(matches!(
            auth.login("admin", "anything123", ip),
            Err(AuthError::NotInitialized)
        ));

        // Reject short password
        assert!(matches!(
            auth.setup_admin("admin", "short", ip),
            Err(AuthError::Validation(_))
        ));

        // First-time setup succeeds
        let s1 = auth.setup_admin("admin", "StrongPass!2026", ip).unwrap();
        assert!(auth.is_initialized());
        assert!(auth.verify_session(&s1.session_id).is_some());
        assert!(auth.verify_csrf(&s1, Some(&s1.csrf_token)));
        assert!(!auth.verify_csrf(&s1, Some("wrong-token")));

        // Second setup rejected
        assert!(matches!(
            auth.setup_admin("admin", "AnotherPass!2026", ip),
            Err(AuthError::AlreadyInitialized)
        ));

        // Login with valid password works
        let s2 = auth.login("admin", "StrongPass!2026", ip).unwrap();
        assert_ne!(s1.session_id, s2.session_id);

        // Password change revokes s1, preserves s2
        auth.change_password(&s2.session_id, "StrongPass!2026", "NewStrongPass!99")
            .unwrap();
        assert!(auth.verify_session(&s1.session_id).is_none());
        assert!(auth.verify_session(&s2.session_id).is_some());

        // Rate limiting triggers after 8 bad attempts
        let attacker = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99));
        for _ in 0..MAX_LOGIN_FAILURES_PER_WINDOW {
            assert!(matches!(
                auth.login("admin", "wrong-pass", attacker),
                Err(AuthError::InvalidCredentials)
            ));
        }
        assert!(matches!(
            auth.login("admin", "NewStrongPass!99", attacker),
            Err(AuthError::RateLimited { .. })
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_or_corrupt_auth_file_recovers_gracefully_after_power_cut() {
        let dir =
            std::env::temp_dir().join(format!("gs-web-auth-corrupt-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("web_auth.json");

        // Simulate 0-byte file left after sudden ext4 power cut
        fs::write(&auth_path, b"").unwrap();
        let auth = AuthManager::load_or_create(&dir, Duration::from_secs(3600)).unwrap();
        assert!(!auth.is_initialized());

        // Simulate truncated JSON
        fs::write(&auth_path, b"{\"version\":1,").unwrap();
        let auth2 = AuthManager::load_or_create(&dir, Duration::from_secs(3600)).unwrap();
        assert!(!auth2.is_initialized());
        assert!(dir.join("web_auth.json.corrupt").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}

use crate::core::env::write_owner_only_file;
use crate::core::model::Result;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use rand::RngCore;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use subtle::ConstantTimeEq;

pub fn token_path(state_dir: &Path) -> PathBuf {
    state_dir.join("broker.token")
}

pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Load existing persisted `broker.token` (`0600`), or generate and save one on first run.
pub fn ensure_persisted_token(state_dir: &Path) -> Result<String> {
    let path = token_path(state_dir);
    if path.is_file() {
        let existing = fs::read_to_string(&path)?.trim().to_string();
        if existing.len() >= 32 {
            return Ok(existing);
        }
    }
    rotate_token(state_dir)
}

/// Generate a fresh 256-bit password and overwrite `broker.token` atomically (`0600`).
pub fn rotate_token(state_dir: &Path) -> Result<String> {
    let tok = generate_token();
    let path = token_path(state_dir);
    write_owner_only_file(&path, format!("{tok}\n").as_bytes())?;
    Ok(tok)
}

pub fn verify_bearer_constant_time(expected: &str, auth_header: &str) -> bool {
    let Some(provided) = auth_header.strip_prefix("Bearer ").map(str::trim) else {
        return false;
    };
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

pub fn is_valid_loopback_host(host: &str, port: u16) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h == format!("127.0.0.1:{port}")
        || h == format!("localhost:{port}")
        || h == format!("[::1]:{port}")
        || h == "127.0.0.1"
        || h == "localhost"
}

pub fn validate_host_and_origin(headers: &HeaderMap, port: u16) -> bool {
    // Reject any non-empty Origin header (browser CORS disabled; blocks cross-site/DNS rebinding).
    if let Some(origin) = headers.get(header::ORIGIN) {
        if let Ok(s) = origin.to_str() {
            if !s.trim().is_empty() {
                return false;
            }
        } else {
            return false;
        }
    }
    // Validate Host header is strictly loopback.
    if let Some(host) = headers.get(header::HOST) {
        matches!(host.to_str(), Ok(h) if is_valid_loopback_host(h, port))
    } else {
        true
    }
}

#[derive(Clone)]
pub struct AuthState {
    pub state_dir: PathBuf,
    pub port: u16,
    pub token: Arc<RwLock<String>>,
}

impl AuthState {
    pub fn new(state_dir: PathBuf, port: u16, token: String) -> Self {
        Self {
            state_dir,
            port,
            token: Arc::new(RwLock::new(token)),
        }
    }

    pub fn current_token(&self) -> String {
        // Reload if rotated on disk so `zed-thread token rotate` takes effect immediately.
        let path = token_path(&self.state_dir);
        if let Ok(raw) = fs::read_to_string(&path) {
            let trimmed = raw.trim();
            if trimmed.len() >= 32 {
                let mut guard = self.token.write().unwrap();
                if *guard != trimmed {
                    *guard = trimmed.to_string();
                }
                return guard.clone();
            }
        }
        self.token.read().unwrap().clone()
    }
}

pub async fn auth_middleware(State(auth): State<AuthState>, req: Request, next: Next) -> Response {
    if !validate_host_and_origin(req.headers(), auth.port) {
        return (
            StatusCode::FORBIDDEN,
            "forbidden: non-loopback Host or non-empty Origin header rejected",
        )
            .into_response();
    }

    let expected = auth.current_token();
    let authorized = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|h| verify_bearer_constant_time(&expected, h))
        .unwrap_or(false);

    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            "unauthorized: invalid or missing bearer token",
        )
            .into_response();
    }

    next.run(req).await
}

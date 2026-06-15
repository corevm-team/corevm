//! Authentication for the CoreSAN management API and peer mesh.
//!
//! A single shared secret (`[peer].secret`) gates the whole HTTP API:
//!   * peers send it as the `X-CoreSAN-Secret` header (see `peer/client.rs`);
//!   * service callers (vmm-server, vmm-cluster) send it as `Authorization: Bearer <secret>`;
//!   * the web UI in standalone mode sends a user JWT as `Authorization: Bearer <jwt>`,
//!     which is validated against `[auth].jwt_secret` (the issuing vmm-server's secret).
//!
//! Backward compatible: when BOTH the shared secret and the JWT secret are empty
//! (single-node / un-provisioned deployments) every request is allowed, preserving
//! the previous unauthenticated behaviour. Enforcement turns on automatically once a
//! secret is configured (the appliance installer distributes one cluster-wide).

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{StatusCode, HeaderMap, Uri};
use axum::middleware::Next;
use axum::response::Response;
use serde::{Deserialize, Serialize};

use crate::state::CoreSanState;

/// Header name for peer / shared-secret authentication.
pub const PEER_SECRET_HEADER: &str = "X-CoreSAN-Secret";

/// Liveness endpoint left open so external probes don't need a credential.
const PUBLIC_PATHS: &[&str] = &["/api/health"];

/// JWT claims accepted from the web UI. Mirrors vmm-server's token shape so the
/// same user token validates here (HS256, `Validation::default()` enforces `exp`).
#[derive(Debug, Serialize, Deserialize, Clone)]
struct Claims {
    sub: i64,
    username: String,
    role: String,
    exp: i64,
    iat: i64,
}

fn validate_jwt(token: &str, secret: &str) -> Result<Claims, String> {
    use jsonwebtoken::{decode, DecodingKey, Validation};
    decode::<Claims>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &Validation::default(),
    )
    .map(|d| d.claims)
    .map_err(|e| e.to_string())
}

/// Bearer token from the `Authorization` header (scheme match is case-insensitive
/// per RFC 7235). May carry the shared service secret OR a user JWT.
fn header_bearer(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = v.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let tok = rest.trim();
    if tok.is_empty() { None } else { Some(tok.to_string()) }
}

/// Token from a `?token=` query param (for browser EventSource/WebSocket-style
/// URLs). Only ever validated as a JWT — never compared to the long-lived shared
/// secret, so the high-value secret cannot be smuggled through a logged URL.
fn query_token(uri: &Uri) -> Option<String> {
    let q = uri.query()?;
    for pair in q.split('&') {
        if let Some(tok) = pair.strip_prefix("token=") {
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }
    None
}

/// Axum middleware enforcing CoreSAN API authentication. Wire it with
/// `from_fn_with_state` so it can read the configured secrets from app state.
pub async fn require_san_auth(
    State(state): State<Arc<CoreSanState>>,
    request: Request,
    next: Next,
) -> Result<Response, (StatusCode, String)> {
    let path = request.uri().path();
    if PUBLIC_PATHS.contains(&path) {
        return Ok(next.run(request).await);
    }

    // Read the current (hot-swappable) secrets; the guard is held for the whole fn.
    let secrets = state.auth_secrets.load();
    let secret = &secrets.peer_secret;
    let jwt_secret = &secrets.jwt_secret;

    // Auth disabled: no credentials configured (single-node / dev / pre-upgrade).
    if secret.is_empty() && jwt_secret.is_empty() {
        return Ok(next.run(request).await);
    }

    let headers = request.headers();

    // (1) Peer mesh: X-CoreSAN-Secret header == shared secret.
    if !secret.is_empty() {
        if let Some(h) = headers.get(PEER_SECRET_HEADER).and_then(|v| v.to_str().ok()) {
            if h == secret.as_str() {
                return Ok(next.run(request).await);
            }
        }
    }

    // (2) Authorization: Bearer — either the shared service secret, or a user JWT.
    if let Some(tok) = header_bearer(headers) {
        if !secret.is_empty() && tok == *secret {
            return Ok(next.run(request).await);
        }
        if !jwt_secret.is_empty() && validate_jwt(&tok, jwt_secret).is_ok() {
            return Ok(next.run(request).await);
        }
    }

    // (3) ?token= query param — accepted as a user JWT ONLY (never the service secret).
    if !jwt_secret.is_empty() {
        if let Some(tok) = query_token(request.uri()) {
            if validate_jwt(&tok, jwt_secret).is_ok() {
                return Ok(next.run(request).await);
            }
        }
    }

    Err((StatusCode::UNAUTHORIZED, "Unauthorized: missing or invalid CoreSAN credentials".into()))
}

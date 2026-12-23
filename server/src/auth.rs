//! Optional caller authentication: `Authorization: Bearer <PROVIZ_API_TOKEN>`.
//!
//! The catalog holds every model's price and `/complete` spends the provider keys, so a
//! deployment that is reachable by anything but its own callers should set a token. Without
//! one the server stays open, as it always was (local use, the subprocess of the Python client).
//!
//! To add a token to a running deployment without cutting off a caller that does not send it
//! yet: set it with `PROVIZ_API_TOKEN_REQUIRED=false`, wait until
//! `proviz_unauthenticated_requests_total` stops rising, then require it.

use std::sync::Arc;

use axum::{
    extract::{MatchedPath, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    Json, Router,
};
use serde_json::json;

use crate::metrics::METRICS;

/// Probes and the Prometheus scrape: no price, no content, no spending.
const OPEN_PATHS: [&str; 2] = ["/health", "/metrics"];

struct Auth {
    token: String,
    required: bool,
}

/// `router` behind the token; unchanged when `token` is unset or blank.
pub fn protect(router: Router, token: Option<String>, required: bool) -> Router {
    let token = token.unwrap_or_default().trim().to_string();
    if token.is_empty() {
        return router;
    }
    router.layer(middleware::from_fn_with_state(
        Arc::new(Auth { token, required }),
        check,
    ))
}

async fn check(State(auth): State<Arc<Auth>>, req: Request, next: Next) -> Response {
    if OPEN_PATHS.contains(&req.uri().path()) || carries(req.headers(), &auth.token) {
        return next.run(req).await;
    }
    // The route template, never the raw path: a caller cannot create series.
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or("unknown", |p| p.as_str());
    METRICS.record_unauthenticated(route, auth.required);
    if !auth.required {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(json!({ "error": "unauthorized" })),
    )
        .into_response()
}

fn carries(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|given| same(given.trim().as_bytes(), token.as_bytes()))
}

/// Compares every byte, so the response time does not tell how much of a guess was right.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

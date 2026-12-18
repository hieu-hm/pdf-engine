//! HTTP API.
//!
//! * `GET  /health`                    browsers alive, tabs busy (no token)
//! * `GET  /metrics`                   Prometheus text (no token)
//! * `POST /assets/check`              `{"sha256": [...]}` -> `{"missing": [...]}`
//! * `PUT  /assets/{sha256}`           the asset's bytes
//! * `POST /render`                    a [`RenderRequest`] -> `application/pdf`,
//!                                     or 409 `{"missing": [urls]}` when strict

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tracing::{error, info, warn};

use crate::assets::{AssetCache, PutError};
use crate::cdp::Pool;
use crate::config::Config;
use crate::metrics::{Gauges, Metrics};
use crate::render::{self, RenderError, RenderRequest};

pub struct AppState {
    pub cfg: Config,
    pub pool: Pool,
    pub cache: Arc<AssetCache>,
    pub metrics: Arc<Metrics>,
    clients: HashMap<String, String>, // token -> client name
}

impl AppState {
    pub fn new(cfg: Config, pool: Pool, cache: Arc<AssetCache>) -> AppState {
        let clients = cfg.tokens.iter().map(|(name, token)| (token.clone(), name.clone())).collect();
        AppState { cfg, pool, cache, metrics: Arc::new(Metrics::default()), clients }
    }

    fn client(&self, headers: &HeaderMap) -> Result<String, ApiError> {
        if self.clients.is_empty() {
            return Ok("-".into());
        }
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .unwrap_or_default();
        self.clients
            .get(token)
            .cloned()
            .ok_or_else(|| ApiError(StatusCode::UNAUTHORIZED, "missing or unknown token".into()))
    }
}

pub struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    let limit = state.cfg.max_request_mb.max(1) * 1024 * 1024;
    Router::new()
        .route("/health", get(health))
        .route("/metrics", get(metrics))
        .route("/assets/check", post(check_assets))
        .route("/assets/{sha}", put(put_asset))
        .route("/render", post(render_pdf))
        .layer(DefaultBodyLimit::max(limit))
        .with_state(state)
}

async fn health(State(st): State<Arc<AppState>>) -> Response {
    let alive = st.pool.alive().await;
    let status = if alive > 0 { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    let body = json!({
        "status": if alive > 0 { "ok" } else { "down" },
        "version": env!("CARGO_PKG_VERSION"),
        "browsers": alive, "tabs": st.pool.tabs(), "busy": st.pool.busy(),
    });
    (status, Json(body)).into_response()
}

async fn metrics(State(st): State<Arc<AppState>>) -> Response {
    let gauges = Gauges {
        tabs: st.pool.tabs(),
        busy: st.pool.busy(),
        browsers: st.pool.alive().await,
        cache_bytes: st.cache.bytes(),
    };
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], st.metrics.render(&gauges)).into_response()
}

#[derive(Deserialize)]
struct CheckRequest {
    sha256: Vec<String>,
}

async fn check_assets(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CheckRequest>,
) -> Result<Response, ApiError> {
    st.client(&headers)?;
    let missing: Vec<&String> = req.sha256.iter().filter(|sha| !st.cache.has(sha)).collect();
    Ok(Json(json!({"missing": missing})).into_response())
}

async fn put_asset(
    State(st): State<Arc<AppState>>,
    Path(sha): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    st.client(&headers)?;
    match st.cache.put(&sha, &body).await {
        Ok(()) => {
            st.metrics.assets_put.fetch_add(1, Ordering::Relaxed);
            st.metrics.assets_put_bytes.fetch_add(body.len() as u64, Ordering::Relaxed);
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(PutError::Invalid) => Err(ApiError(StatusCode::BAD_REQUEST, "not a SHA-256".into())),
        Err(PutError::Mismatch(actual)) => {
            Err(ApiError(StatusCode::BAD_REQUEST, format!("content hashes to {actual}, not {sha}")))
        }
        Err(PutError::Io(e)) => {
            error!("cannot store asset {sha}: {e}");
            Err(ApiError(StatusCode::INSUFFICIENT_STORAGE, "cannot store the asset".into()))
        }
    }
}

async fn render_pdf(State(st): State<Arc<AppState>>, headers: HeaderMap, body: Bytes) -> Result<Response, ApiError> {
    let client = st.client(&headers)?;
    let req: RenderRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError(StatusCode::BAD_REQUEST, format!("bad render request: {e}")))?;
    drop(body);
    let records = req.bodies.len();
    let started = Instant::now();
    let limit = Duration::from_secs(st.cfg.job_timeout_secs.max(1));
    let outcome = tokio::time::timeout(limit, render::render(&st, req)).await;
    let elapsed = started.elapsed();
    let m = &st.metrics;
    match outcome {
        Err(_) => {
            m.renders_failed.fetch_add(1, Ordering::Relaxed);
            warn!(client, records, "job abandoned after {}s", limit.as_secs());
            Err(ApiError(StatusCode::GATEWAY_TIMEOUT, format!("not printed in {}s", limit.as_secs())))
        }
        Ok(Err(RenderError::Bad(msg))) => Err(ApiError(StatusCode::BAD_REQUEST, msg)),
        Ok(Err(RenderError::Missing(urls))) => {
            m.renders_missing.fetch_add(1, Ordering::Relaxed);
            info!(client, records, missing = urls.len(), "resources missing");
            Ok((StatusCode::CONFLICT, Json(json!({"missing": urls}))).into_response())
        }
        Ok(Err(RenderError::Failed(e))) => {
            m.renders_failed.fetch_add(1, Ordering::Relaxed);
            error!(client, records, "print failed: {e:#}");
            Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))
        }
        Ok(Ok(done)) => {
            m.renders_ok.fetch_add(1, Ordering::Relaxed);
            m.records.fetch_add(records as u64, Ordering::Relaxed);
            m.pages.fetch_add(done.pages as u64, Ordering::Relaxed);
            m.render_ms.fetch_add(elapsed.as_millis() as u64, Ordering::Relaxed);
            let timings = done.timings.iter().map(|(k, v)| format!("{k}={v:.3}")).collect::<Vec<_>>().join(",");
            info!(client, records, pages = done.pages, kb = done.pdf.len() / 1024,
                  secs = format!("{:.2}", elapsed.as_secs_f64()), timings, missing = done.missing.len(), "printed");
            let mut response = (StatusCode::OK, [(header::CONTENT_TYPE, "application/pdf")], done.pdf).into_response();
            let h = response.headers_mut();
            h.insert("x-pdf-pages", HeaderValue::from(done.pages));
            h.insert("x-pdf-missing", HeaderValue::from(done.missing.len()));
            if let Ok(v) = HeaderValue::from_str(&timings) {
                h.insert("x-pdf-timings", v);
            }
            Ok(response)
        }
    }
}

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::net::TcpListener;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tracing::{info, warn};

use crate::manager::{AddDownloadRequest, DownloadManager};

pub const DEFAULT_API_PORT: u16 = 15151;

#[derive(Clone)]
struct ApiState {
    manager: DownloadManager,
    default_save_dir: PathBuf,
    on_show: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Debug, Serialize)]
pub struct PingResponse {
    pub app: &'static str,
    pub version: &'static str,
    pub ok: bool,
}

#[derive(Debug, Deserialize)]
pub struct ApiAddRequest {
    pub url: String,
    pub filename: Option<String>,
    pub save_dir: Option<PathBuf>,
    pub queue_id: Option<String>,
    pub max_connections: Option<u32>,
    pub expected_sha256: Option<String>,
    pub referer: Option<String>,
    pub cookie: Option<String>,
    pub user_agent: Option<String>,
    #[serde(default)]
    pub mirror_urls: Vec<String>,
    #[serde(default)]
    pub allow_duplicate: bool,
    #[serde(default = "default_true")]
    pub start_immediately: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: String,
}

pub fn build_router(manager: DownloadManager, default_save_dir: PathBuf) -> Router {
    build_router_with_show(manager, default_save_dir, None)
}

pub fn build_router_with_show(
    manager: DownloadManager,
    default_save_dir: PathBuf,
    on_show: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin, _req_parts| {
            origin.to_str().ok().is_some_and(is_allowed_origin)
        }))
        .allow_methods(Any)
        .allow_headers(Any);

    let state = ApiState {
        manager,
        default_save_dir,
        on_show,
    };

    Router::new()
        .route("/ping", get(handle_ping))
        .route("/show", post(handle_show))
        .route("/downloads", get(handle_list_downloads))
        .route("/downloads/clear-completed", post(handle_clear_completed))
        .route("/add", post(handle_add))
        .route("/downloads/{id}/pause", post(handle_pause))
        .route("/downloads/{id}/resume", post(handle_resume))
        .route("/downloads/{id}/redownload", post(handle_redownload))
        .route("/downloads/{id}/verify", post(handle_verify))
        .route("/downloads/{id}", delete(handle_remove))
        .layer(cors)
        .layer(middleware::from_fn(reject_untrusted_origins))
        .with_state(state)
}

fn is_allowed_origin(origin: &str) -> bool {
    match url::Url::parse(origin) {
        Ok(parsed) => match parsed.scheme() {
            "moz-extension" | "chrome-extension" | "extension" => true,
            "http" => matches!(
                parsed.host_str(),
                Some("127.0.0.1" | "localhost" | "[::1]")
            ),
            _ => false,
        },
        Err(_) => false,
    }
}

/// Block cross-origin CSRF requests from arbitrary web pages to `127.0.0.1:15151`.
/// Allows browser extension origins, exact loopback origins, and native/CLI requests without `Origin`.
async fn reject_untrusted_origins(req: Request, next: Next) -> Response {
    if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok())
        && !is_allowed_origin(origin)
    {
        warn!("blocked cross-origin API request from untrusted origin: {origin}");
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                error: "untrusted origin".to_string(),
            }),
        )
            .into_response();
    }
    next.run(req).await
}

/// Bind and serve the loopback browser extension API on `127.0.0.1:<port>`.
pub async fn serve_loopback(
    manager: DownloadManager,
    default_save_dir: PathBuf,
    port: u16,
) -> std::io::Result<()> {
    serve_loopback_with_show(manager, default_save_dir, port, None).await
}

pub async fn serve_loopback_with_show(
    manager: DownloadManager,
    default_save_dir: PathBuf,
    port: u16,
    on_show: Option<Arc<dyn Fn() + Send + Sync>>,
) -> std::io::Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;
    info!("browser extension API listening on http://{addr}");
    let router = build_router_with_show(manager, default_save_dir, on_show);
    axum::serve(listener, router).await
}

/// Spawn the loopback API on a background task, logging instead of crashing if the port is busy.
pub fn spawn_loopback(
    manager: DownloadManager,
    default_save_dir: PathBuf,
    port: u16,
) -> tokio::task::JoinHandle<()> {
    spawn_loopback_with_show(manager, default_save_dir, port, None)
}

pub fn spawn_loopback_with_show(
    manager: DownloadManager,
    default_save_dir: PathBuf,
    port: u16,
    on_show: Option<Arc<dyn Fn() + Send + Sync>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        if let Err(err) = serve_loopback_with_show(manager, default_save_dir, port, on_show).await {
            warn!("browser extension API stopped on 127.0.0.1:{port}: {err}");
        }
    })
}

async fn handle_show(State(state): State<ApiState>) -> StatusCode {
    if let Some(ref cb) = state.on_show {
        cb();
    }
    StatusCode::NO_CONTENT
}

async fn handle_ping() -> Json<PingResponse> {
    Json(PingResponse {
        app: "md-download-manager",
        version: env!("CARGO_PKG_VERSION"),
        ok: true,
    })
}

async fn handle_list_downloads(State(state): State<ApiState>) -> impl IntoResponse {
    let mut list = state.manager.list_snapshots();
    for item in &mut list {
        item.cookie = None;
    }
    Json(list)
}

async fn handle_clear_completed(State(state): State<ApiState>) -> impl IntoResponse {
    match state.manager.clear_completed() {
        Ok(removed) => (StatusCode::OK, Json(serde_json::json!({ "removed": removed }))).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

fn validate_api_filename(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('\0') {
        return None;
    }
    let mut comps = std::path::Path::new(trimmed).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(c)), None) => {
            let s = c.to_string_lossy().to_string();
            if s.is_empty() || s == "." || s == ".." {
                None
            } else {
                Some(s)
            }
        }
        _ => None,
    }
}

async fn handle_add(
    State(state): State<ApiState>,
    Json(req): Json<ApiAddRequest>,
) -> impl IntoResponse {
    if let Some(ref custom_dir) = req.save_dir {
        let has_parent = custom_dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir));
        if has_parent {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    error: "invalid save_dir (parent traversal not allowed)".to_string(),
                }),
            )
                .into_response();
        }
        let base = std::fs::canonicalize(&state.default_save_dir)
            .unwrap_or_else(|_| state.default_save_dir.clone());
        let resolved = if custom_dir.is_absolute() {
            std::fs::canonicalize(custom_dir).unwrap_or_else(|_| custom_dir.clone())
        } else {
            let joined = base.join(custom_dir);
            std::fs::canonicalize(&joined).unwrap_or(joined)
        };
        if !resolved.starts_with(&base) {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    error: "save_dir must be within the default downloads directory".to_string(),
                }),
            )
                .into_response();
        }
    }

    let filename = match req.filename {
        Some(raw) if !raw.trim().is_empty() => match validate_api_filename(&raw) {
            Some(clean) => Some(clean),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorBody {
                        error: "invalid filename".to_string(),
                    }),
                )
                    .into_response();
            }
        },
        _ => None,
    };

    let add_req = AddDownloadRequest {
        url: req.url,
        save_dir: req.save_dir.unwrap_or_else(|| state.default_save_dir.clone()),
        filename,
        queue_id: req.queue_id,
        max_connections: req.max_connections,
        expected_sha256: req.expected_sha256,
        referer: req.referer,
        cookie: req.cookie,
        user_agent: req.user_agent,
        mirror_urls: req.mirror_urls,
        allow_duplicate: req.allow_duplicate,
        start_immediately: req.start_immediately,
    };

    match state.manager.add_download(add_req) {
        Ok(rec) => (StatusCode::CREATED, Json(rec)).into_response(),
        Err(crate::error::CoreError::DuplicateUrl { existing_id }) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "duplicate": true,
                "existing_id": existing_id
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

async fn handle_pause(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.manager.pause_download(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

async fn handle_resume(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.manager.resume_download(&id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

async fn handle_redownload(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state
        .manager
        .redownload_with_mode(&id, crate::manager::RedownloadMode::Rename)
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

async fn handle_verify(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.manager.verify_download(&id) {
        Ok(()) => StatusCode::ACCEPTED.into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

async fn handle_remove(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // Stop active transfer if running and delete DB row (keep file on disk by default).
    match state.manager.remove_download(&id, false) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
            .into_response(),
    }
}

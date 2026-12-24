use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::any;
use betterlite_config::sections::dashboard_assets::Settings;
use betterlite_server_base::docs_routes::redirect_location;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_guardrails::assets::paths::{PathError, safe_join};
use betterlite_server_ops::app_setup::ui_folder::DEFAULT_RUNTIME_UI_PATH;
use thiserror::Error;
use tokio::task::JoinSet;

use super::files::{self, File};
use crate::auth::route_match::decoded_route_path;

const UI: &str = "/ui";

pub struct Paths {
    pub packaged_ui: PathBuf,
    pub packaged_assets: PathBuf,
    pub runtime_ui: PathBuf,
    pub runtime_assets: PathBuf,
}

impl Paths {
    #[must_use]
    pub fn resolve(settings: &Settings, executable: &Path) -> Self {
        let packaged_assets = executable.parent().unwrap_or_else(|| Path::new("."));
        let packaged_ui = packaged_assets.join("ui");
        let (ui, assets) = if settings.non_root {
            (
                Path::new(DEFAULT_RUNTIME_UI_PATH),
                Path::new("/var/lib/litellm/assets"),
            )
        } else {
            (packaged_ui.as_path(), packaged_assets)
        };
        Self {
            runtime_ui: settings
                .ui_path
                .as_deref()
                .map_or_else(|| ui.to_owned(), PathBuf::from),
            runtime_assets: settings
                .assets_path
                .as_deref()
                .map_or_else(|| assets.to_owned(), PathBuf::from),
            packaged_ui,
            packaged_assets: packaged_assets.to_owned(),
        }
    }
}

#[derive(Debug, Error)]
pub enum UiAssetError {
    #[error("invalid dashboard URI path")]
    Invalid,
    #[error("unsafe dashboard path: {0}")]
    Unsafe(#[from] PathError),
    #[error("invalid dashboard path encoding: {0}")]
    Encoding(#[from] str::Utf8Error),
    #[error("cannot open dashboard file at {path:?}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

impl IntoResponse for UiAssetError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Read { source, .. } if source.kind() == io::ErrorKind::PermissionDenied => {
                StatusCode::UNAUTHORIZED
            }
            Self::Read { .. } | Self::Invalid | Self::Encoding(_) | Self::Unsafe(_) => {
                StatusCode::NOT_FOUND
            }
        };
        files::detail(status)
    }
}

pub fn decode_ui_asset_path(input: &[u8]) -> Result<String, UiAssetError> {
    if input.len() > 8192 {
        return Err(UiAssetError::Invalid);
    }
    let raw = str::from_utf8(input)?;
    let path = raw.split_once('?').map_or(raw, |(before, _query)| before);
    let relative = path.strip_prefix('/').unwrap_or(path);
    let decoded = decoded_route_path(relative).ok_or(UiAssetError::Invalid)?;
    if decoded.starts_with('/')
        || decoded.contains(['\\', '\0'])
        || decoded.split('/').any(|part| part == "..")
    {
        return Err(UiAssetError::Invalid);
    }
    Ok(decoded)
}

#[derive(Clone)]
struct Mount {
    prefix: &'static str,
    folder: PathBuf,
    scalar: String,
}

pub(super) fn routes(mut router: Router, folder: &Path, scalar: &str) -> Router {
    for prefix in [UI, "/_next", "/litellm-asset-prefix/_next"] {
        let handler = any(serve).with_state(Mount {
            prefix,
            folder: folder.to_owned(),
            scalar: scalar.to_owned(),
        });
        router = router
            .route(prefix, handler.clone())
            .route(&format!("{prefix}/"), handler.clone())
            .route(&format!("{prefix}/{{*path}}"), handler);
    }
    router
}

fn redirect(request: &Request, scalar: &str) -> Response {
    let root = get_request_root_path(request.extensions(), scalar);
    let uri = request.uri();
    let mut target = format!("{}{}/", root.trim_end_matches('/'), uri.path());
    if let Some(query) = uri.query() {
        target.push('?');
        target.push_str(query);
    }
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    Redirect::temporary(&redirect_location(host, &target)).into_response()
}

async fn serve(State(mount): State<Mount>, request: Request) -> Response {
    let path = request.uri().path();
    if path == mount.prefix {
        return redirect(&request, &mount.scalar);
    }
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        let mut response = files::detail(StatusCode::METHOD_NOT_ALLOWED);
        response
            .headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return response;
    }
    let tail = path.strip_prefix(mount.prefix).unwrap_or(path);
    let Ok(relative) = decode_ui_asset_path(tail.as_bytes()) else {
        return files::detail(StatusCode::NOT_FOUND);
    };
    let html = mount.prefix == UI;
    let directory_url = relative.is_empty() || relative.ends_with('/');
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || lookup(&mount.folder, html, &relative));
    match tasks.join_next().await {
        Some(Ok(Ok(file))) => {
            if file.index && !directory_url {
                return redirect(&request, &mount.scalar);
            }
            files::stream(request, file).await
        }
        Some(Ok(Err(error))) => error.into_response(),
        Some(Err(error)) => {
            tracing::error!(%error, "dashboard lookup failed");
            files::detail(StatusCode::INTERNAL_SERVER_ERROR)
        }
        None => files::detail(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

fn lookup(folder: &Path, html: bool, relative: &str) -> Result<File, UiAssetError> {
    let base = if html {
        folder.to_owned()
    } else {
        safe_join(folder, &["_next"])?
    };
    let path = safe_join(&base, &[relative])?;
    if let Some(metadata) = regular(&path)? {
        return Ok(File {
            path,
            metadata,
            index: false,
            missing: false,
        });
    }
    if !html {
        return Err(UiAssetError::Invalid);
    }
    let index = safe_join(&base, &[relative, "index.html"])?;
    if let Some(metadata) = regular(&index)? {
        return Ok(File {
            path: index,
            metadata,
            index: true,
            missing: false,
        });
    }
    let fallback = safe_join(&base, &["404.html"])?;
    let metadata = regular(&fallback)?.ok_or(UiAssetError::Invalid)?;
    Ok(File {
        path: fallback,
        metadata,
        index: false,
        missing: true,
    })
}

fn regular(path: &Path) -> Result<Option<fs::Metadata>, UiAssetError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.is_file().then_some(metadata)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(source) => Err(UiAssetError::Read {
            path: path.to_owned(),
            source,
        }),
    }
}

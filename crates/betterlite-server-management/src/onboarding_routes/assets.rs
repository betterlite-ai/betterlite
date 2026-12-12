use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse as _, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_config::ui_theme::UIThemeEnvironment;
use betterlite_server_base::docs_routes::redirect_location;
use betterlite_server_guardrails::assets::images::{
    AssetLogger, ResolvedImage, resolve_local_image,
};
use serde::{Deserialize, Serialize};
use tokio::fs::File;
use tokio::task::JoinSet;
use tokio_util::io::ReaderStream;
use tracing::dispatcher;

use super::error::Detail;
use super::input::Issue;

#[derive(Clone)]
pub struct Assets {
    pub theme: UIThemeEnvironment,
    pub home: Option<PathBuf>,
    pub directory: Option<PathBuf>,
    pub non_root: bool,
    pub bundled: PathBuf,
    pub dashboard: PathBuf,
}

impl AssetLogger for Assets {
    fn debug(&self, message: &str) {
        tracing::debug!("{message}");
    }
    fn warning(&self, message: &str) {
        tracing::warn!("{message}");
    }
}

#[derive(Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Theme {
    #[default]
    Light,
    Dark,
    #[serde(other)]
    Invalid,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "lowercase")]
enum Variant {
    #[default]
    Full,
    Monogram,
    #[serde(other)]
    Invalid,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Image {
    theme: Theme,
    variant: Variant,
}

impl Image {
    fn issues(&self) -> Vec<Issue> {
        let mut errors = Vec::new();
        if self.theme == Theme::Invalid {
            errors.push(Issue {
                kind: "literal_error",
                loc: vec!["query", "theme"],
                msg: "Input should be 'light' or 'dark'",
            });
        }
        if matches!(self.variant, Variant::Invalid) {
            errors.push(Issue {
                kind: "literal_error",
                loc: vec!["query", "variant"],
                msg: "Input should be 'full' or 'monogram'",
            });
        }
        errors
    }
}

#[derive(Serialize)]
struct Logo<'asset> {
    logo_url: &'asset str,
}

enum Source {
    Remote(String),
    Local(ResolvedImage),
    Missing(&'static str),
    Invalid(Vec<Issue>),
}

impl Assets {
    pub(super) fn router(self) -> Router {
        let url = |State(assets): State<Arc<Self>>| async move {
            let logo_url = assets
                .theme
                .logo_url
                .as_deref()
                .filter(|value| value.starts_with("https://") || value.starts_with("http://"))
                .unwrap_or_default();
            Json(Logo { logo_url }).into_response()
        };
        let image = |State(assets): State<Arc<Self>>, Query(query): Query<Image>| {
            respond(move || assets.logo(&query))
        };
        let favicon = |State(assets): State<Arc<Self>>| respond(move || assets.icon());
        Router::new()
            .route("/get_logo_url", get(url))
            .route("/get_image", get(image))
            .route("/get_favicon", get(favicon))
            .with_state(Arc::new(self))
    }

    fn icon(&self) -> Source {
        let custom = self.theme.favicon_url.as_deref().unwrap_or_default();
        let missing = if custom.is_empty() {
            "Default favicon not found"
        } else {
            if let Some(icon) = self.custom(custom) {
                return icon;
            }
            tracing::warn!(
                "LITELLM_FAVICON_URL {custom:?} is not a supported image file or does not exist, falling back to default favicon"
            );
            "Favicon not found"
        };
        let path = self.dashboard.join("favicon.ico");
        if path.is_file() {
            Source::Local(ResolvedImage {
                path,
                media_type: "image/x-icon",
            })
        } else {
            Source::Missing(missing)
        }
    }

    fn custom(&self, candidate: &str) -> Option<Source> {
        if candidate.starts_with("https://") || candidate.starts_with("http://") {
            return Some(Source::Remote(redirect_location(None, candidate)));
        }
        resolve_local_image(candidate, self.home.as_deref(), self).map(Source::Local)
    }

    fn logo(&self, query: &Image) -> Source {
        let errors = query.issues();
        if !errors.is_empty() {
            return Source::Invalid(errors);
        }
        let directory = self.prepare_directory();
        let dark = query.theme == Theme::Dark;
        let candidates = [
            self.theme.logo_url_dark.as_deref().filter(|_| dark),
            self.theme.logo_url.as_deref(),
        ];
        for candidate in candidates
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            if let Some(source) = self.custom(candidate) {
                return source;
            }
            tracing::warn!(
                "Custom UI logo {candidate:?} is not a supported image file or does not exist, falling back"
            );
        }
        let stem = if matches!(query.variant, Variant::Monogram) {
            "logo_monogram"
        } else {
            "logo"
        };
        self.default_logo(directory, stem, dark)
    }

    pub(super) fn assets_directory(&self) -> &Path {
        let default = if self.non_root {
            Path::new("/var/lib/litellm/assets")
        } else {
            &self.bundled
        };
        self.directory.as_deref().unwrap_or(default)
    }

    fn prepare_directory(&self) -> &Path {
        let directory = self.assets_directory();
        if directory.as_os_str().is_empty() {
            tracing::warn!("Empty assets directory, falling back to bundled logos");
            return &self.bundled;
        }
        if !directory.exists() {
            if let Err(error) = fs::create_dir_all(directory) {
                tracing::warn!(
                    "Cannot create assets directory at {}: {error}. Logo caching may not work. Using current directory for assets.",
                    directory.display()
                );
                return &self.bundled;
            }
            self.debug(&format!(
                "Created assets directory at {}",
                directory.display()
            ));
        }
        directory
    }

    fn default_logo(&self, directory: &Path, stem: &str, dark: bool) -> Source {
        let light_name = format!("{stem}.png");
        let dark_name = format!("{stem}_dark.png");
        let name = if dark && self.bundled.join(&dark_name).is_file() {
            &dark_name
        } else {
            &light_name
        };
        let cached = directory.join(name);
        let path = if cached.exists() {
            cached
        } else {
            self.bundled.join(name)
        };
        if let Some(valid) = path
            .to_str()
            .and_then(|candidate| resolve_local_image(candidate, self.home.as_deref(), self))
        {
            return Source::Local(valid);
        }
        let light = self.bundled.join(light_name);
        if light.is_file() {
            Source::Local(ResolvedImage {
                path: light,
                media_type: "image/png",
            })
        } else {
            Source::Missing("Default logo not found")
        }
    }
}

async fn respond<F>(resolve: F) -> Response
where
    F: FnOnce() -> Source + Send + 'static,
{
    let dispatch = dispatcher::get_default(Clone::clone);
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || dispatcher::with_default(&dispatch, resolve));
    match jobs.join_next().await {
        Some(Ok(Source::Remote(url))) => Redirect::temporary(&url).into_response(),
        Some(Ok(Source::Missing(detail))) => {
            (StatusCode::NOT_FOUND, Json(Detail { detail })).into_response()
        }
        Some(Ok(Source::Invalid(detail))) => {
            (StatusCode::UNPROCESSABLE_ENTITY, Json(Detail { detail })).into_response()
        }
        Some(Ok(Source::Local(image))) => {
            let Ok(file) = File::open(&image.path).await else {
                return StatusCode::NOT_FOUND.into_response();
            };
            let Ok(metadata) = file.metadata().await else {
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            };
            let headers = [
                (header::CONTENT_TYPE, image.media_type.to_owned()),
                (header::CONTENT_LENGTH, metadata.len().to_string()),
            ];
            (headers, Body::from_stream(ReaderStream::new(file))).into_response()
        }
        Some(Err(_)) | None => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

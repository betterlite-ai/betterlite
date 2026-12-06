pub mod error;
mod handlers;
pub mod logo;
pub mod model;
pub mod ports;
mod tests;
pub mod url;

use std::env;
use std::path::PathBuf;
use std::str;
use std::sync::Arc;

use axum::Router;
use axum::routing::{get, patch, post};
use tokio::sync::Mutex;

use self::handlers::{get_ui_theme_settings, update_ui_theme_settings, upload_logo};
use self::ports::{ConfigOverlayPort, ThemeAudit, ThemeStorage};
use crate::config_override_support::environment::RuntimeEnvironment;

pub const UPLOADS_DIRECTORY: &str = "uploads";

// What the routes share: the runtime environment B1646 updates, B8380's saves, B065's audit queue and the upload folder
#[derive(Clone)]
pub struct UiThemeState {
    pub environment: Arc<Mutex<RuntimeEnvironment>>,
    pub storage: Arc<dyn ThemeStorage>,
    pub audit: Arc<dyn ThemeAudit>,
    pub uploads: PathBuf,
}

impl UiThemeState {
    #[must_use]
    pub fn new(
        environment: Arc<Mutex<RuntimeEnvironment>>,
        storage: Arc<dyn ThemeStorage>,
        audit: Arc<dyn ThemeAudit>,
    ) -> Self {
        Self {
            environment,
            storage,
            audit,
            uploads: uploads_directory(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct HttpState {
    pub(crate) theme: UiThemeState,
    pub(crate) overlay: Arc<dyn ConfigOverlayPort>,
}

// The public branding route is mounted without B052; the update and upload routes go behind it
pub struct UiThemeRouters {
    pub public: Router,
    pub keyed: Router,
}

pub fn routes(theme: UiThemeState, overlay: Arc<dyn ConfigOverlayPort>) -> UiThemeRouters {
    let state = HttpState { theme, overlay };
    UiThemeRouters {
        public: Router::new()
            .route("/get/ui_theme_settings", get(get_ui_theme_settings))
            .with_state(state.clone()),
        keyed: Router::new()
            .route("/update/ui_theme_settings", patch(update_ui_theme_settings))
            .route("/upload/logo", post(upload_logo))
            .with_state(state),
    }
}

// os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "uploads"), beside this binary
#[must_use]
pub fn uploads_directory() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|executable| {
            executable
                .parent()
                .map(|parent| parent.join(UPLOADS_DIRECTORY))
        })
        .unwrap_or_else(|| PathBuf::from(UPLOADS_DIRECTORY))
}

// Fuzz entry point: "j" a theme body, "m" a multipart logo body, other bytes a content-type line then the body
#[cfg(any(test, feature = "testing"))]
pub fn fuzz_ui_theme_input(input: &[u8]) {
    let Some((mode, rest)) = input.split_first() else {
        return;
    };
    match *mode {
        b'j' => {
            let _decoded = model::decode_ui_theme_request(rest);
        }
        b'm' => {
            let _decoded = logo::decode_logo_upload(Some("multipart/form-data; boundary=b"), rest);
        }
        _ => {
            let Some(position) = rest.iter().position(|byte| *byte == b'\n') else {
                return;
            };
            let (content_type, remainder) = rest.split_at(position);
            let body = remainder.get(1..).unwrap_or_default();
            let Ok(content_type_text) = str::from_utf8(content_type) else {
                return;
            };
            let _decoded = logo::decode_logo_upload(Some(content_type_text), body);
        }
    }
}

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::AuthContext;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

use crate::config_override_support::environment::RuntimeEnvironment;
use crate::ui_theme_routes::ports::{
    ConfigOverlayPort, ConfigOverlayPortError, ReloadedConfig, ThemeAudit, ThemeAuditEntry,
    ThemeStorage, ThemeStorageError,
};
use crate::ui_theme_routes::{UiThemeRouters, UiThemeState, routes};

pub(super) struct Setup {
    pub(super) config: BTreeMap<String, JsonValue>,
    pub(super) baseline: Option<BTreeMap<String, JsonValue>>,
    pub(super) boot: BTreeMap<String, String>,
    pub(super) overlay_error: Option<ConfigOverlayPortError>,
    pub(super) storage_enabled: bool,
    pub(super) config_error: Option<ThemeStorageError>,
    pub(super) environment_error: Option<ThemeStorageError>,
    pub(super) uploads: Option<PathBuf>,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            config: BTreeMap::new(),
            baseline: None,
            boot: BTreeMap::new(),
            overlay_error: None,
            storage_enabled: true,
            config_error: None,
            environment_error: None,
            uploads: None,
        }
    }
}

pub(super) fn setup(config: JsonValue) -> Setup {
    Setup {
        config: object(config),
        baseline: None,
        boot: BTreeMap::new(),
        overlay_error: None,
        storage_enabled: true,
        config_error: None,
        environment_error: None,
        uploads: None,
    }
}

pub(super) fn config_with_theme(theme: JsonValue) -> Setup {
    setup(json!({"litellm_settings": {"ui_theme_config": theme}}))
}

pub(super) fn object(value: JsonValue) -> BTreeMap<String, JsonValue> {
    let JsonValue::Object(entries) = value else {
        panic!("the test value is an object");
    };
    entries.into_iter().collect()
}

pub(super) struct Harness {
    pub(super) state: UiThemeState,
    pub(super) public: Router,
    pub(super) keyed: Router,
    pub(super) storage: Arc<FakeStorage>,
    pub(super) audit: Arc<FakeAudit>,
    pub(super) overlay: Arc<FakeOverlay>,
    pub(super) _temp: TempDir,
}

pub(super) struct FakeOverlay {
    pub(super) result: Result<ReloadedConfig, ConfigOverlayPortError>,
    pub(super) reloads: AtomicUsize,
}

#[async_trait]
impl ConfigOverlayPort for FakeOverlay {
    async fn reload_config(&self) -> Result<ReloadedConfig, ConfigOverlayPortError> {
        self.reloads.fetch_add(1, Ordering::Relaxed);
        self.result.clone()
    }
}

pub(super) struct FakeStorage {
    pub(super) enabled: bool,
    pub(super) config_error: Option<ThemeStorageError>,
    pub(super) environment_error: Option<ThemeStorageError>,
    pub(super) saved: Mutex<Vec<BTreeMap<String, JsonValue>>>,
    pub(super) baselines: Mutex<Vec<Option<BTreeMap<String, JsonValue>>>>,
    pub(super) environment_saves: Mutex<Vec<BTreeMap<String, Option<String>>>>,
}

#[async_trait]
impl ThemeStorage for FakeStorage {
    fn store_model_in_db(&self) -> bool {
        self.enabled
    }

    async fn save_config(&self, config: ReloadedConfig) -> Result<(), ThemeStorageError> {
        self.saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(config.values);
        self.baselines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(config.baseline);
        match self.config_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn save_environment_variables(
        &self,
        changes: BTreeMap<String, Option<String>>,
    ) -> Result<(), ThemeStorageError> {
        self.environment_saves
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(changes);
        match self.environment_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RecordedAudit {
    pub(super) before: Option<JsonValue>,
    pub(super) after: JsonValue,
    pub(super) user_id: Option<String>,
}

#[derive(Default)]
pub(super) struct FakeAudit {
    pub(super) entries: Mutex<Vec<RecordedAudit>>,
}

#[async_trait]
impl ThemeAudit for FakeAudit {
    async fn record_theme_update(&self, entry: ThemeAuditEntry) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedAudit {
                before: entry.before,
                after: entry.after,
                user_id: entry.caller.user_id,
            });
    }
}

fn fake_storage(case: &Setup) -> Arc<FakeStorage> {
    Arc::new(FakeStorage {
        enabled: case.storage_enabled,
        config_error: case.config_error,
        environment_error: case.environment_error,
        saved: Mutex::new(Vec::new()),
        baselines: Mutex::new(Vec::new()),
        environment_saves: Mutex::new(Vec::new()),
    })
}

fn fake_overlay(
    error: Option<ConfigOverlayPortError>,
    values: BTreeMap<String, JsonValue>,
    baseline: Option<BTreeMap<String, JsonValue>>,
) -> Arc<FakeOverlay> {
    let result = match error {
        Some(error) => Err(error),
        None => Ok(ReloadedConfig { values, baseline }),
    };
    Arc::new(FakeOverlay {
        result,
        reloads: AtomicUsize::new(0),
    })
}

pub(super) fn harness(case: Setup) -> Harness {
    let storage = fake_storage(&case);
    let temp = tempfile::tempdir().expect("a temp dir for uploads");
    let uploads = case.uploads.unwrap_or_else(|| temp.path().join("uploads"));
    let overlay = fake_overlay(case.overlay_error, case.config, case.baseline);
    let audit = Arc::new(FakeAudit::default());
    let storage_port: Arc<dyn ThemeStorage> = Arc::clone(&storage);
    let audit_port: Arc<dyn ThemeAudit> = Arc::clone(&audit);
    let overlay_port: Arc<dyn ConfigOverlayPort> = Arc::clone(&overlay);
    let state = UiThemeState {
        environment: Arc::new(AsyncMutex::new(RuntimeEnvironment {
            boot: case.boot,
            overlay: BTreeMap::new(),
        })),
        storage: storage_port,
        audit: audit_port,
        uploads,
    };
    let routers: UiThemeRouters = routes(state.clone(), overlay_port);
    Harness {
        state,
        public: routers.public,
        keyed: routers.keyed,
        storage,
        audit,
        overlay,
        _temp: temp,
    }
}

pub(super) fn principal(role: &str) -> Principal {
    let roles = match role {
        "proxy_admin" => r#"["platform_admin"]"#,
        "proxy_admin_viewer" => r#"["platform_viewer"]"#,
        _ => "[]",
    };
    let source = format!(
        r#"{{"principal_type":"human","subject":"theme-user","user":{{"id":"theme-admin"}},"roles":{roles},"auth_method":"api_key"}}"#
    );
    serde_json::from_str(&source).expect("a test principal")
}

pub(super) fn get_theme() -> Request<Body> {
    Request::builder()
        .uri("/get/ui_theme_settings")
        .body(Body::empty())
        .expect("a GET request")
}

fn with_role(mut request: Request<Body>, role: Option<&str>) -> Request<Body> {
    if let Some(role) = role {
        request.extensions_mut().insert(AuthContext {
            principal: principal(role),
        });
    }
    request
}

pub(super) fn patch_theme(body: &str, role: Option<&str>) -> Request<Body> {
    let request = Request::builder()
        .method("PATCH")
        .uri("/update/ui_theme_settings")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("a PATCH request");
    with_role(request, role)
}

pub(super) fn multipart(filename: Option<&str>, content: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(b"--testboundary\r\n");
    match filename {
        Some(filename) => {
            body.extend_from_slice(b"Content-Disposition: form-data; name=\"file\"; filename=\"");
            body.extend_from_slice(filename.as_bytes());
            body.extend_from_slice(b"\"\r\n\r\n");
        }
        None => body.extend_from_slice(b"Content-Disposition: form-data; name=\"file\"\r\n\r\n"),
    }
    body.extend_from_slice(content);
    body.extend_from_slice(b"\r\n--testboundary--\r\n");
    body
}

pub(super) fn upload(body: Vec<u8>, role: Option<&str>) -> Request<Body> {
    upload_with_type("multipart/form-data; boundary=testboundary", body, role)
}

pub(super) fn upload_with_type(
    content_type: &str,
    body: Vec<u8>,
    role: Option<&str>,
) -> Request<Body> {
    let request = Request::builder()
        .method("POST")
        .uri("/upload/logo")
        .header("content-type", content_type)
        .body(Body::from(body))
        .expect("an upload request");
    with_role(request, role)
}

pub(super) async fn send(app: Router, request: Request<Body>) -> (StatusCode, JsonValue) {
    let response = app.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    let body = serde_json::from_slice(&bytes).expect("a JSON body");
    (status, body)
}

pub(super) fn saved_configs(storage: &FakeStorage) -> Vec<BTreeMap<String, JsonValue>> {
    storage
        .saved
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(super) fn environment_saves(storage: &FakeStorage) -> Vec<BTreeMap<String, Option<String>>> {
    storage
        .environment_saves
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(super) fn audits(audit: &FakeAudit) -> Vec<RecordedAudit> {
    audit
        .entries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

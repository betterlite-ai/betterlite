use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;
use betterlite_server_management::ui_theme_routes::ports::{
    ConfigOverlayPort, ThemeAudit, ThemeStorage,
};
use betterlite_server_management::ui_theme_routes::{UiThemeState, routes};
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

use super::fakes::{Audit, Overlay, Storage};
use super::input::{Input, Operation};
use super::wire;

const THEME_ENV_NAMES: [&str; 3] = ["UI_LOGO_PATH", "UI_LOGO_PATH_DARK", "LITELLM_FAVICON_URL"];

// everything behind the response: the saves, the audit and the three environment names
struct Recorded {
    config_saves: Vec<BTreeMap<String, Value>>,
    environment_saves: Vec<BTreeMap<String, Option<String>>>,
    audit: Vec<Value>,
    environment: BTreeMap<String, Option<String>>,
}

pub(crate) fn exec(input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| wire::failure(error.to_string()))?;
    runtime.block_on(call(input))
}

// one operation through the routes this crate exports, recording the response and every write behind it
async fn call(input: &Input) -> HelperResult {
    let temp = tempfile::tempdir()?;
    let storage = Arc::new(Storage {
        enabled: input.store_model_in_db,
        saved: Mutex::new(Vec::new()),
        environment_saves: Mutex::new(Vec::new()),
    });
    let audit = Arc::new(Audit::default());
    let overlay = Arc::new(Overlay {
        values: input.config.clone(),
    });
    let environment = Arc::new(AsyncMutex::new(RuntimeEnvironment {
        boot: input.environment.clone(),
        overlay: BTreeMap::new(),
    }));
    let storage_port: Arc<dyn ThemeStorage> = Arc::clone(&storage);
    let audit_port: Arc<dyn ThemeAudit> = Arc::clone(&audit);
    let overlay_port: Arc<dyn ConfigOverlayPort> = Arc::clone(&overlay);
    let state = UiThemeState {
        environment: Arc::clone(&environment),
        storage: storage_port,
        audit: audit_port,
        uploads: temp.path().join("uploads"),
    };
    let (status, mut body) = exchange(input, state, overlay_port).await?;
    let upload = upload_output(input, status, &mut body, temp.path())?;
    let snapshot = environment.lock().await.snapshot();
    let recorded = collect(&storage, &audit, &snapshot.values);
    Ok(output(status, body, recorded, upload))
}

async fn exchange(
    input: &Input,
    state: UiThemeState,
    overlay: Arc<dyn ConfigOverlayPort>,
) -> Result<(u16, Value), Box<HelperError>> {
    let routers = routes(state, overlay);
    let app = match input.operation {
        Operation::Get => routers.public,
        Operation::Update | Operation::Upload => routers.keyed,
    };
    let response = app
        .oneshot(request_for(input)?)
        .await
        .map_err(|error| wire::failure(error.to_string()))?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| wire::failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes)?;
    Ok((status, body))
}

fn request_for(input: &Input) -> Result<Request<Body>, Box<HelperError>> {
    match input.operation {
        Operation::Get => wire::json_request("GET", "/get/ui_theme_settings", b"", None),
        Operation::Update => {
            let payload = serde_json::to_vec(&input.body)?;
            wire::json_request(
                "PATCH",
                "/update/ui_theme_settings",
                &payload,
                Some(&input.role),
            )
        }
        Operation::Upload => {
            let content = vec![input.content_byte; input.content_size];
            wire::multipart_request(input.filename.as_deref(), &content, Some(&input.role))
        }
    }
}

// the upload answer keeps its generated name and its size; the random hex and the root go
fn upload_output(
    input: &Input,
    status: u16,
    body: &mut Value,
    root: &Path,
) -> Result<Option<Value>, Box<HelperError>> {
    if input.operation != Operation::Upload || status != 200 {
        return Ok(None);
    }
    wire::normalize_upload_body(body);
    Ok(Some(json!({
        "filename": body.get("filename").cloned().unwrap_or(Value::Null),
        "file_path": body.get("file_path").cloned().unwrap_or(Value::Null),
        "file_size": body.get("file_size").cloned().unwrap_or(Value::Null),
        "written": written_size(root)?,
    })))
}

fn written_size(root: &Path) -> Result<usize, Box<HelperError>> {
    let Ok(listing) = std::fs::read_dir(root.join("uploads")) else {
        return Ok(0);
    };
    let mut total = 0_usize;
    for entry in listing {
        let entry = entry?;
        let metadata = entry.metadata()?;
        let length = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
        total = total.saturating_add(length);
    }
    Ok(total)
}

fn environment_values(values: &BTreeMap<String, String>) -> BTreeMap<String, Option<String>> {
    THEME_ENV_NAMES
        .iter()
        .map(|name| ((*name).to_owned(), values.get(*name).cloned()))
        .collect()
}

fn collect(storage: &Storage, audit: &Audit, values: &BTreeMap<String, String>) -> Recorded {
    let config_saves = storage
        .saved
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let environment_saves = storage
        .environment_saves
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let entries = audit.entries.lock().unwrap_or_else(PoisonError::into_inner);
    let recorded = entries
        .iter()
        .map(|entry| {
            json!({
                "before": entry.before.clone(),
                "after": entry.after.clone(),
                "user_id": entry.caller.user_id.clone(),
            })
        })
        .collect();
    Recorded {
        config_saves,
        environment_saves,
        audit: recorded,
        environment: environment_values(values),
    }
}

fn output(status: u16, body: Value, recorded: Recorded, upload: Option<Value>) -> Value {
    json!({
        "status": status,
        "body": body,
        "environment": recorded.environment,
        "config_saves": recorded.config_saves,
        "environment_saves": recorded.environment_saves,
        "audit": recorded.audit,
        "upload": upload,
    })
}

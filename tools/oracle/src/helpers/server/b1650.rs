use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::PoisonError;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_spend::cost_settings_routes::port::ConfigOverlayPort;
use betterlite_server_spend::cost_settings_routes::port::ConfigOverlayPortError;
use betterlite_server_spend::cost_settings_routes::port::ConfigSnapshot;
use betterlite_server_spend::cost_settings_routes::routes::router;
use betterlite_server_spend::cost_settings_routes::testing::FakeOverlayPort;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

const DISCOUNT: &str = "cost_discount_config";
const MARGIN: &str = "cost_margin_config";
const DISCOUNT_PATH: &str = "/config/cost_discount_config";
const MARGIN_PATH: &str = "/config/cost_margin_config";
const SWITCH: &str = "block_requests_for_models_without_pricing";
const SWITCH_PATH: &str = "/config/block_requests_for_models_without_pricing";

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("unknown cost settings path: {0}")]
    UnknownPath(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

// A bool in a scripted cost-settings call; the newtype keeps struct_excessive_bools off the three switches
#[derive(Debug, Deserialize)]
#[serde(transparent)]
struct CallFlag(bool);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    method: String,
    path: String,
    database_connected: CallFlag,
    store_model_in_db: CallFlag,
    block_unpriced: CallFlag,
    #[serde(default)]
    body: Option<JsonValue>,
    #[serde(default)]
    raw_body: Option<String>,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    reload_failure: Option<String>,
    #[serde(default)]
    save_failure: Option<String>,
    #[serde(default)]
    stored: Option<BTreeMap<String, JsonValue>>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut answers: Vec<Value> = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                answers.push(answer(call).await?);
            }
            Ok(json!(answers))
        })
    }
}

// one cost-settings request through the routes with a scripted port: the handler's reply plus what was saved and published
async fn answer(call: &Call) -> HelperResult {
    let key = setting_key(&call.path).map_err(|error| failure(error.to_string()))?;
    let port = port_for(call);
    let shared = Arc::clone(&port);
    let overlay: Arc<dyn ConfigOverlayPort> = shared;
    let response = router(overlay)
        .oneshot(request_for(call)?)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    let published = BTreeMap::from([(key, published_value(&port, key))]);
    Ok(json!({
        "status": status,
        "body": body,
        "saved": saved_snapshots(&port),
        "published": published,
    }))
}

fn port_for(call: &Call) -> Arc<FakeOverlayPort> {
    let snapshot = call
        .stored
        .as_ref()
        .map_or_else(ConfigSnapshot::default, |values| ConfigSnapshot {
            values: values.clone(),
            baseline: None,
        });
    let mut fake = FakeOverlayPort::new(snapshot).with_block_unpriced(call.block_unpriced.0);
    fake.database_connected = call.database_connected.0;
    fake.store_model_in_db = call.store_model_in_db.0;
    fake.reload_error = call
        .reload_failure
        .as_ref()
        .map(|_| ConfigOverlayPortError::Reload);
    fake.save_error = call
        .save_failure
        .as_ref()
        .map(|_| ConfigOverlayPortError::Save);
    Arc::new(fake)
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let mut builder = Request::builder()
        .method(call.method.as_str())
        .uri(call.path.as_str())
        .extension(auth_context()?);
    if let Some(content_type) = &call.content_type {
        builder = builder.header("content-type", content_type);
    }
    builder
        .body(payload_for(call)?)
        .map_err(|error| failure(error.to_string()))
}

fn payload_for(call: &Call) -> Result<Body, Box<HelperError>> {
    if let Some(raw) = &call.raw_body {
        return Ok(Body::from(raw.clone()));
    }
    let Some(body) = &call.body else {
        return Ok(Body::empty());
    };
    let bytes = serde_json::to_vec(body).map_err(|error| failure(error.to_string()))?;
    Ok(Body::from(bytes))
}

// the runtime value the Python side reads from litellm after the call: the last published map or the switch flag
fn published_value(port: &FakeOverlayPort, key: &str) -> Value {
    if key == SWITCH {
        return Value::Bool(port.block_unpriced());
    }
    let published = port
        .published
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    published
        .iter()
        .rev()
        .find(|update| update.key == key)
        .map_or_else(|| json!({}), |update| update.value.clone())
}

fn saved_snapshots(port: &FakeOverlayPort) -> Vec<BTreeMap<String, JsonValue>> {
    let saved = port.saved.lock().unwrap_or_else(PoisonError::into_inner);
    saved
        .iter()
        .map(|snapshot| snapshot.values.clone())
        .collect()
}

fn setting_key(path: &str) -> Result<&'static str, Failure> {
    match path {
        DISCOUNT_PATH => Ok(DISCOUNT),
        MARGIN_PATH => Ok(MARGIN),
        SWITCH_PATH => Ok(SWITCH),
        other => Err(Failure::UnknownPath(other.to_owned())),
    }
}

// the authenticated caller only has to exist, as the Python side overrides the key check with an empty key
fn auth_context() -> Result<AuthContext, Box<HelperError>> {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"oracle-user","auth_method":"api_key"}"#,
    )
    .map_err(|error| failure(error.to_string()))?;
    Ok(AuthContext { principal })
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("Internal"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

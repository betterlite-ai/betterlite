mod fixtures;

use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use axum::body::{Body, to_bytes};
use axum::http::{Method as HttpMethod, Request};
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_ops::coordination_redis_routes::route::router;
use serde::Deserialize;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use self::fixtures::harness::{CaseDatabase, World, context};
use self::fixtures::records::audit_row;

const SETTINGS_PATH: &str = "/coordination_redis/settings";
const TEST_PATH: &str = "/coordination_redis/settings/test";

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    method: Method,
    #[serde(default)]
    role: Role,
    // None sends no body; an empty object is still a body FastAPI validates.
    #[serde(default)]
    body: Option<Value>,
    // The LiteLLM_Config general_settings row the database already holds, as a whole.
    #[serde(default)]
    persisted_row: Option<Value>,
    // The general_settings block the config file loads, unchanged by the request.
    #[serde(default)]
    file_general_settings: BTreeMap<String, Value>,
    #[serde(default)]
    db: Option<bool>,
    #[serde(default)]
    store_model_in_db: Option<bool>,
    #[serde(default)]
    audit: Option<bool>,
    #[serde(default)]
    probe: Probe,
    #[serde(default)]
    probe_message: Option<String>,
    #[serde(default)]
    changed_by: Option<String>,
    #[serde(default)]
    environment: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Method {
    Get,
    Save,
    Test,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    #[default]
    ProxyAdmin,
    ProxyAdminViewer,
}

// What the throwaway client does when the test route builds it and pings it.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Probe {
    #[default]
    Healthy,
    Error,
    BuildError,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = super::auth_policy_support::runtime()?;
        runtime.block_on(run_calls(input))
    }
}

async fn run_calls(input: &Input) -> HelperResult {
    let mut answers = Vec::with_capacity(input.calls.len());
    for call in &input.calls {
        answers.push(answer(call).await?);
    }
    Ok(json!({ "calls": answers }))
}

async fn answer(call: &Call) -> Result<Value, Box<HelperError>> {
    let world = World::build(call);
    let caller = context(call.role)?;
    let request = request_for(call, caller)?;
    let response = router(world.state())
        .oneshot(request)
        .await
        .or_value_error()?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    let body = serde_json::from_slice::<Value>(&bytes).or_value_error()?;
    let stored = world
        .database
        .as_deref()
        .map_or(Value::Null, CaseDatabase::last_write);
    let rows: Vec<Value> = {
        let records = world
            .audit
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        records.iter().map(audit_row).collect()
    };
    Ok(json!({
        "status": status.as_u16(),
        "body": body,
        "stored": stored,
        "invalidated": world.invalidation.calls.load(Ordering::Relaxed),
        "audit": rows,
        "probe": {
            "built": world.probe.counters.built.load(Ordering::Relaxed),
            "pinged": world.probe.counters.pinged.load(Ordering::Relaxed),
            "disconnected": world.probe.counters.disconnected.load(Ordering::Relaxed),
        },
    }))
}

fn request_for(call: &Call, caller: AuthContext) -> Result<Request<Body>, Box<HelperError>> {
    let (method, uri) = match call.method {
        Method::Get => (HttpMethod::GET, SETTINGS_PATH),
        Method::Save => (HttpMethod::POST, SETTINGS_PATH),
        Method::Test => (HttpMethod::POST, TEST_PATH),
    };
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(changed_by) = &call.changed_by {
        builder = builder.header("litellm-changed-by", changed_by.as_str());
    }
    if call.body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let bytes = call
        .body
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()
        .or_value_error()?
        .unwrap_or_default();
    let mut request = builder.body(Body::from(bytes)).or_value_error()?;
    let _previous = request.extensions_mut().insert(caller);
    Ok(request)
}

mod fakes;
mod input;
mod setup;
mod world;

use std::sync::PoisonError;

use self::input::{Call, Input};
use self::setup::{World, auth_context, failure, world};
use self::world::{Calls, TestKey};
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::api::fine_tuning_routes::routes;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

const KEPT_HEADERS: [&str; 5] = [
    "x-litellm-model-id",
    "x-litellm-cache-key",
    "x-litellm-model-api-base",
    "x-litellm-model-region",
    "x-litellm-version",
];

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?
            .block_on(run_all(&input.calls))
    }
}

async fn run_all(calls: &[Call]) -> HelperResult {
    let mut answers: Vec<Value> = Vec::with_capacity(calls.len());
    for call in calls {
        answers.push(answer(call).await?);
    }
    Ok(json!(answers))
}

async fn answer(call: &Call) -> Result<Value, Box<HelperError>> {
    let World {
        state,
        sdk,
        executor,
        hooks,
    } = world(call)?;
    let response = routes(state)
        .oneshot(request_for(call)?)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status();
    let headers = kept_headers(response.headers());
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    let outcome = classify(status, &body);
    Ok(json!({
        "status": status.as_u16(),
        "validation": outcome.validation,
        "error": outcome.error,
        "job": outcome.job,
        "page": outcome.page,
        "headers": headers,
        "sdk": recorded(&sdk.calls),
        "executor": executor.as_ref().map(|fake| recorded(&fake.calls)),
        "success": recorded(&hooks.successes),
        "failure": recorded(&hooks.failures),
        "statuses": recorded_all(&hooks.statuses),
    }))
}

// the four shapes a route answers: validation detail, proxy error, one job or a page
struct Outcome {
    validation: Value,
    error: Value,
    job: Value,
    page: Value,
}

fn classify(status: StatusCode, body: &Value) -> Outcome {
    if status == StatusCode::UNPROCESSABLE_ENTITY {
        return Outcome {
            validation: body.get("detail").cloned().unwrap_or(Value::Null),
            error: Value::Null,
            job: Value::Null,
            page: Value::Null,
        };
    }
    if status.is_success() {
        let Some(id) = body.get("id") else {
            return Outcome {
                validation: Value::Null,
                error: Value::Null,
                job: Value::Null,
                page: body.clone(),
            };
        };
        let job = json!({
            "id": id,
            "status": body.get("status").cloned().unwrap_or(Value::Null),
            "training_file": body.get("training_file").cloned().unwrap_or(Value::Null),
        });
        return Outcome {
            validation: Value::Null,
            error: Value::Null,
            job,
            page: Value::Null,
        };
    }
    Outcome {
        validation: Value::Null,
        error: body.get("error").cloned().unwrap_or(Value::Null),
        job: Value::Null,
        page: Value::Null,
    }
}

fn recorded(calls: &Calls) -> Value {
    calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .first()
        .cloned()
        .unwrap_or(Value::Null)
}

fn recorded_all(calls: &Calls) -> Value {
    Value::Array(calls.lock().unwrap_or_else(PoisonError::into_inner).clone())
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let context = auth_context(&call.caller)?;
    let mut builder = Request::builder()
        .method(call.method.as_str())
        .uri(call.uri())
        .extension(TestKey)
        .extension(context);
    if !call.body.is_empty() {
        builder = builder.header("content-type", "application/json");
    }
    builder
        .body(Body::from(call.body.clone()))
        .map_err(|error| failure(error.to_string()))
}

fn kept_headers(headers: &HeaderMap) -> Value {
    let mut kept = serde_json::Map::new();
    for name in KEPT_HEADERS {
        let Some(value) = headers.get(name) else {
            continue;
        };
        let Ok(text) = value.to_str() else {
            continue;
        };
        kept.insert(String::from(name), Value::String(text.to_owned()));
    }
    Value::Object(kept)
}

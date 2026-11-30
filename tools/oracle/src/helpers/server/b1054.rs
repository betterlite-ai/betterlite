mod input;
mod setup;
mod world;

use std::sync::PoisonError;

use self::input::{Call, Input};
use self::setup::{auth_context, failure, world};
use self::world::TestKey;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request};
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::api::fine_tuning_cancel::routes;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?
            .block_on(async {
                let mut answers: Vec<Value> = Vec::with_capacity(input.calls.len());
                for call in &input.calls {
                    answers.push(answer(call).await?);
                }
                Ok(json!(answers))
            })
    }
}

async fn answer(call: &Call) -> Result<Value, Box<HelperError>> {
    let fixture = world(call)?;
    let response = routes(fixture.state.clone())
        .oneshot(request_for(call)?)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let headers = headers_value(response.headers());
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    let (job, error) = outcome(status, &body);
    Ok(json!({
        "status": status,
        "job": job,
        "error": error,
        "headers": headers,
        "sdk": fixture
            .sdk
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .first()
            .cloned()
            .unwrap_or(Value::Null),
        "executor": fixture.executor.as_ref().map(|executor| {
            executor
                .calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .first()
                .cloned()
                .unwrap_or(Value::Null)
        }),
        "success": fixture
            .hooks
            .successes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .first()
            .cloned()
            .unwrap_or(Value::Null),
        "failure": fixture
            .hooks
            .failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .first()
            .cloned()
            .unwrap_or(Value::Null),
    }))
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let context = auth_context(&call.caller)?;
    Request::builder()
        .method("POST")
        .uri(call.uri())
        .extension(TestKey)
        .extension(context)
        .body(Body::from(call.body.clone()))
        .map_err(|error| failure(error.to_string()))
}

fn outcome(status: u16, body: &Value) -> (Value, Value) {
    if status < 400 {
        let job = json!({
            "id": body.get("id").cloned().unwrap_or(Value::Null),
            "status": body.get("status").cloned().unwrap_or(Value::Null),
        });
        return (job, Value::Null);
    }
    (
        Value::Null,
        body.get("error").cloned().unwrap_or(Value::Null),
    )
}

const KEPT_HEADERS: [&str; 5] = [
    "x-litellm-model-id",
    "x-litellm-cache-key",
    "x-litellm-model-api-base",
    "x-litellm-model-region",
    "x-litellm-version",
];

fn headers_value(headers: &HeaderMap) -> Value {
    let mut values = serde_json::Map::new();
    for (name, value) in headers {
        if !KEPT_HEADERS.contains(&name.as_str()) {
            continue;
        }
        if let Ok(text) = value.to_str() {
            values.insert(name.as_str().to_owned(), Value::String(text.to_owned()));
        }
    }
    Value::Object(values)
}

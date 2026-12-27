mod fakes;
mod input;
mod logging;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::api::responses_input_tokens::ports::{
    Authentication, ResponsesInputTokensState,
};
use betterlite_server::api::responses_input_tokens::routes;
use betterlite_server_base::auth_context::AuthContext;
use serde_json::{Value, json};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

use self::fakes::{FakeCompact, FakeCounter, FakePreCall};
use self::input::Call;

pub(crate) struct Op;

impl Helper for Op {
    type Input = input::Input;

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

// one route call through the adapter with scripted ports, answering what the route wrote and what it called
async fn answer(call: &Call) -> HelperResult {
    let counter = Arc::new(FakeCounter::new(call.counter_tokens));
    let compact = Arc::new(FakeCompact::new(
        call.compact_reply.clone(),
        call.compact_failure,
    ));
    let cache =
        ToolCallStore::new(Arc::new(|| 0.0_f64)).map_err(|error| failure(error.to_string()))?;
    let state = Arc::new(ResponsesInputTokensState {
        limits: ApiLimits::default(),
        request_body: RequestBodySettings::default(),
        authentication: Authentication::Required,
        version: String::from("1.105.1"),
        cache: Some(Arc::new(cache)),
        pre_call: Arc::new(FakePreCall),
        compact: Arc::<FakeCompact>::clone(&compact),
        counter: Arc::<FakeCounter>::clone(&counter),
    });
    let response = routes(state)
        .oneshot(request_for(call)?)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_err(|error| failure(error.to_string()))?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|error| failure(error.to_string()))?;
    Ok(json!({
        "status": status,
        "body": body,
        "counted": counter.recorded(),
        "processed": compact.recorded(),
        "handled": compact.handled.load(Ordering::Relaxed),
    }))
}

fn request_for(call: &Call) -> Result<Request<Body>, Box<HelperError>> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(call.path.as_str())
        .header("content-type", "application/json");
    if call.authorized {
        builder = builder.extension(auth_context()?);
    }
    let payload = serde_json::to_vec(&call.body).map_err(|error| failure(error.to_string()))?;
    builder
        .body(Body::from(payload))
        .map_err(|error| failure(error.to_string()))
}

// the authenticated caller only has to exist, as the Python helper's dev-mode master key lets its requests through
fn auth_context() -> Result<AuthContext, Box<HelperError>> {
    let principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"oracle-user","auth_method":"api_key"}"#,
    )
    .map_err(|error| failure(error.to_string()))?;
    Ok(AuthContext { principal })
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        message,
        status: None,
        error_type: None,
        param: None,
        code: None,
        class: String::from("Internal"),
    })
}

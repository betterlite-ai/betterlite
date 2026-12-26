use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_policy::pipeline::PipelineExecutionResult;

use super::error::PipelineTestError;
use super::request::{decode_pipeline_test_request, parse_pipeline};
use crate::guardrail_dispatch::ports::CallerToolCalls;
use crate::guardrails::pipeline_executor::executor::translation::NoEndpointTranslation;
use crate::guardrails::pipeline_executor::executor::{ExecuteSteps, PipelineExecutor};
use betterlite_server_base::auth_context::AuthContext;

// The executor the route runs pipelines through; whoever mounts the route builds it
#[derive(Clone)]
pub struct PipelineTestState {
    pub executor: Arc<PipelineExecutor>,
    // the one tool-call store, read through the authenticated key's view
    pub tool_calls: Arc<dyn CallerToolCalls>,
}

pub fn router(state: PipelineTestState) -> Router {
    Router::new()
        .route("/policies/test-pipeline", post(test_pipeline))
        .with_state(state)
}

// LiteLLM's POST /policies/test-pipeline from policy_endpoints.py
async fn test_pipeline(
    State(state): State<PipelineTestState>,
    Extension(context): Extension<AuthContext>,
    key: Option<Extension<UserAPIKeyAuth>>,
    body: Bytes,
) -> Result<Json<PipelineExecutionResult>, PipelineTestError> {
    let request = decode_pipeline_test_request(&body)?;
    let pipeline = parse_pipeline(&request.pipeline)?;
    let mut data = RequestData::new();
    data.insert("messages".to_owned(), messages(&request.test_messages));
    data.insert("model".to_owned(), GuardrailValue::Text("test".to_owned()));
    data.insert(
        "metadata".to_owned(),
        GuardrailValue::Object(BTreeMap::new()),
    );
    let tool_calls = state
        .tool_calls
        .for_key(key.as_ref().map(|Extension(held)| held));
    let result = state
        .executor
        .execute_steps::<NoEndpointTranslation>(ExecuteSteps {
            steps: &pipeline.steps,
            mode: pipeline.mode,
            data: &mut data,
            user_api_key_dict: &context.principal,
            tool_calls: &tool_calls,
            call_type: "completion",
            policy_name: "test-pipeline",
            raw_request_snapshot: None,
            streaming_chunks: None,
            endpoint_translation: None,
        })
        .await
        .map_err(|source| PipelineTestError::Execution { source })?;
    Ok(Json(result))
}

fn messages(request_messages: &[BTreeMap<String, String>]) -> GuardrailValue {
    GuardrailValue::Array(
        request_messages
            .iter()
            .map(|message| {
                GuardrailValue::Object(
                    message
                        .iter()
                        .map(|(key, value)| (key.clone(), GuardrailValue::Text(value.clone())))
                        .collect(),
                )
            })
            .collect(),
    )
}

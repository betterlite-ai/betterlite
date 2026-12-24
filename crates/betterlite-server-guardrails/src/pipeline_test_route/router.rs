use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_policy::pipeline::PipelineExecutionResult;

use super::error::PipelineTestError;
use super::request::{decode_pipeline_test_request, parse_pipeline};
use crate::guardrails::pipeline_executor::executor::translation::NoEndpointTranslation;
use crate::guardrails::pipeline_executor::executor::{ExecuteSteps, PipelineExecutor};
use betterlite_server_base::auth_context::AuthContext;

// The executor startup installed, read per request since the proxy installs it after the routes mount; None until then
pub trait InstalledExecutor: Send + Sync {
    fn executor(&self) -> Option<Arc<PipelineExecutor>>;
}

#[derive(Clone)]
pub struct PipelineTestState {
    pub executor: Arc<dyn InstalledExecutor>,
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
    let executor = state
        .executor
        .executor()
        .ok_or(PipelineTestError::NotInstalled)?;
    let result = executor
        .execute_steps::<NoEndpointTranslation>(ExecuteSteps {
            steps: &pipeline.steps,
            mode: pipeline.mode,
            data: &mut data,
            user_api_key_dict: &context.principal,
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

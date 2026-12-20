#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::extract::FromRequestParts as _;
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::prompt_contracts::PromptParams;
use secrecy::ExposeSecret as _;
use std::time::Duration;

use super::{Execution, ExecutionError, apply_transport, prepare};
use crate::api::request_intake::IntakeCaller;
use crate::auth::auth_key_lookup::tests::caller_through_key_stage;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::tests::state_for;
use crate::state::ServerState;

struct Complete {
    count: AtomicUsize,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Complete {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        assert!(matches!(input.route_type, RouteType::Completion));
        assert_eq!(input.request.uri.path(), "/prompts/test");
        assert_eq!(input.request.headers["x-litellm-call-id"], "original");
        assert_eq!(team_id(input.key), Some("team"));
        assert_eq!(input.version, None);
        assert_eq!(input.model, None);
        assert!(!input.skip_guardrails);
        assert_eq!(input.data.get("stream"), Some(&JsonValue::Bool(true)));
        let mut output = self.step.pre_call(input).await?;
        output
            .data
            .insert("stream".to_owned(), JsonValue::Bool(false));
        Ok(output)
    }
}

fn demo_server() -> Arc<ServerState> {
    let source = "model_list:\n  - model_name: demo\n    litellm_params: {model: openai/gpt-4o-mini, api_base: 'http://127.0.0.1:9/v1', api_key: dummy, mock_response: hello}\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

#[tokio::test]
async fn one_step_can_return_json() {
    let state = demo_server();
    let mut execution = Execution::new(&state);
    let step = Arc::new(Complete {
        count: AtomicUsize::new(0),
        step: Arc::clone(&execution.step),
    });
    execution.step = Arc::<Complete>::clone(&step);
    let auth = caller_through_key_stage(r#"{"team_id":"team"}"#);
    let (mut parts, ()) = Request::post("/prompts/test")
        .extension(state)
        .extension(auth)
        .header("x-litellm-call-id", "original")
        .body(())
        .unwrap()
        .into_parts();
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let data = serde_json::from_str(
        r#"{"model":"demo","stream":true,"messages":[{"role":"user","content":"Hi"}]}"#,
    )
    .unwrap();
    let response = execution.run(&caller, &parts, &data).await.unwrap();
    assert_eq!(step.count.load(Ordering::SeqCst), 1);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["x-litellm-call-id"], "original");
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("hello"));
}

#[tokio::test]
async fn filters_internal_fields() {
    let (mut parts, ()) = Request::post("/prompts/test")
        .body(())
        .unwrap()
        .into_parts();
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let original: PromptParams = serde_json::from_str(
        r#"{"model":"before","messages":[],"custom":"yes","secret_fields":"bad","metadata":{},"litellm_metadata":{}}"#,
    )
    .unwrap();
    let data = serde_json::from_str(r#"{"model":"after","messages":[{"role":"user","content":"Hi"}],"extra_headers":{"x-demo":"ok"},"custom":"yes","secret_fields":"bad","metadata":{"token":"hidden"},"litellm_metadata":{"user":"private"},"litellm_call_id":"id","stream":true,"max_tokens":5}"#).unwrap();
    let prepared = prepare(&caller, &original, &data).unwrap();
    assert_eq!(prepared.request.model.as_deref(), Some("after"));
    assert!(prepared.request.stream);
    assert_eq!(prepared.request.max_tokens, Some(5));
    assert!(prepared.has_content);
    assert_eq!(prepared.request.passthrough.len(), 2);
    assert!(prepared.request.passthrough.contains_key("extra_headers"));
    assert_eq!(prepared.request.passthrough["custom"], "yes");
}

#[tokio::test]
async fn transport_uses_prepared_values() {
    let server = demo_server();
    let mut deployment = server.executor.deployments.first().unwrap().clone();
    let mut data = serde_json::from_str(r#"{"api_key":"override","organization":"customer","timeout":8,"stream_timeout":2,"num_retries":1}"#).unwrap();
    apply_transport(&mut deployment, &mut data);
    assert!(data.is_empty());
    assert_eq!(deployment.organization.as_deref(), Some("customer"));
    assert_eq!(deployment.timeout, Duration::from_secs(8));
    assert_eq!(
        deployment.api_key.as_ref().unwrap().expose_secret(),
        "override"
    );
    assert!(deployment.authorization.is_none());
    let mut invalid = serde_json::from_str(r#"{"timeout":-1}"#).unwrap();
    apply_transport(&mut deployment, &mut invalid);
    assert_eq!(deployment.timeout, Duration::from_secs(8));
}

#[test]
fn execution_debug_is_private() {
    let source = serde_json::from_str::<bool>(r#""private body""#).unwrap_err();
    let failure = ExecutionError::Encode(source);
    assert_eq!(format!("{failure:?}"), "could not encode the chat request");
}

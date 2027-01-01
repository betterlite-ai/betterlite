#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::extract::FromRequestParts as _;
use axum::http::{Request, StatusCode};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_tokenizer::count::error::CountError;

use super::{Execution, ExecutionError};
use crate::api::request_intake::IntakeCaller;
use crate::auth::auth_key_lookup::tests::caller_through_key_stage;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::tests::state_for;
use crate::server::error::ChatCallsError;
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
        assert_eq!(output.data["api_version"], "2026-01-01");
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
    // the booted proxy, whose startup installs the router the prompt route plans on
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    let mut execution = Execution::new(&state);
    let step = Arc::new(Complete {
        count: AtomicUsize::new(0),
        step: Arc::clone(&execution.step),
    });
    execution.step = Arc::<Complete>::clone(&step);
    let auth = caller_through_key_stage(r#"{"team_id":"team"}"#);
    let (mut parts, ()) = Request::post("/prompts/test?api-version=2026-01-01")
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
    let response = execution.run(&caller, parts, &data).await.unwrap();
    assert_eq!(step.count.load(Ordering::SeqCst), 1);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["x-litellm-call-id"], "original");
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("hello"));
}

#[tokio::test]
async fn the_prompt_execution_takes_the_server_chat_calls() {
    let state = demo_server();
    let execution = Execution::new(&state);
    let chat = execution.chat.as_ref().unwrap();
    let calls = state.chat_calls().unwrap();
    assert!(ptr::addr_eq(Arc::as_ptr(&chat.calls), Arc::as_ptr(&calls)));
}

#[tokio::test]
async fn the_prompt_execution_keeps_the_server_chat_calls_error() {
    let state = demo_server();
    let failure = Arc::new(ChatCallsError::Counter {
        source: CountError::LimitsOverflow,
    });
    assert!(state.chat_calls.cell.set(Err(Arc::clone(&failure))).is_ok());
    let execution = Execution::new(&state);
    let Err(error) = &execution.chat else {
        panic!("the prompt execution built a chat state over a failed chat calls build");
    };
    let ExecutionError::Calls(source) = error.as_ref() else {
        panic!("the prompt execution failed for another reason: {error}");
    };
    assert!(Arc::ptr_eq(source, &failure));
}

#[test]
fn execution_debug_is_private() {
    let source = serde_json::from_str::<bool>(r#""private body""#).unwrap_err();
    let failure = ExecutionError::Encode(source);
    assert_eq!(format!("{failure:?}"), "could not encode the chat request");
}

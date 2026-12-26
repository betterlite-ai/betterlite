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
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::prompt_contracts::PromptParams;
use betterlite_openai::openai_base_config::Object;
use betterlite_tokenizer::count::error::CountError;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::time::Duration;

use super::{Execution, ExecutionError, apply_transport, prepare, provider_request};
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
    let response = execution.run(&caller, &parts, &data).await.unwrap();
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
        r#"{"model":"before","messages":[],"custom":"yes","secret_fields":"bad","private":"given","success_callback":"name","router_settings_override":{},"metadata":{},"litellm_metadata":{}}"#,
    )
    .unwrap();
    let data = serde_json::from_str(r#"{"model":"after","messages":[{"role":"user","content":"Hi"}],"extra_headers":{"x-demo":"ok"},"custom":"yes","secret_fields":"bad","private":"hidden","litellm_trusted_callback_vars":{"private":"hidden"},"success_callback":"name","router_settings_override":{},"metadata":{"token":"hidden"},"litellm_metadata":{"user":"private"},"litellm_call_id":"id","stream":true,"max_tokens":5}"#).unwrap();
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
    let mut data =
        serde_json::from_str(r#"{"api_key":"override","organization":"customer","timeout":8}"#)
            .unwrap();
    apply_transport(&mut deployment, &mut data).unwrap();
    assert!(data.is_empty());
    assert_eq!(deployment.organization.as_deref(), Some("customer"));
    assert_eq!(deployment.timeout, Duration::from_secs(8));
    assert_eq!(
        deployment.api_key.as_ref().unwrap().expose_secret(),
        "override"
    );
    assert!(deployment.authorization.is_none());
    let mut absent =
        serde_json::from_str(r#"{"api_key":null,"organization":null,"timeout":null}"#).unwrap();
    apply_transport(&mut deployment, &mut absent).unwrap();
    assert!(absent.is_empty());
    assert_eq!(deployment.timeout, Duration::from_secs(8));
}

#[rstest]
#[case::timeout("timeout", "-1")]
#[case::string_timeout("timeout", r#""1""#)]
#[case::retry_count("num_retries", "0")]
#[case::stream_timeout("stream_timeout", "2")]
#[case::credential("api_key", "7")]
#[case::organization("organization", "true")]
#[tokio::test]
async fn rejects_transport(#[case] field: &str, #[case] value: &str) {
    let server = demo_server();
    let mut deployment = server.executor.deployments.first().unwrap().clone();
    let mut data = serde_json::from_str(&format!(r#"{{"{field}":{value}}}"#)).unwrap();
    let failure = apply_transport(&mut deployment, &mut data).unwrap_err();
    assert!(matches!(failure,ExecutionError::Parameter { name } if name == field));
}

#[tokio::test]
async fn replays_chat_options() {
    let (mut parts, ()) = Request::post("/prompts/test")
        .body(())
        .unwrap()
        .into_parts();
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let source = r#"{"model":"demo","messages":[],"stream_chunk_size":4,"allowed_openai_params":["seed"],"headers":{"x-demo":"yes"},"fallbacks":["alternate"]}"#;
    let original = serde_json::from_str(source).unwrap();
    let mut data = serde_json::from_str::<Object>(source).unwrap();
    data.insert("api_version".to_owned(), JsonValue::String("v2".to_owned()));
    data.insert("ttl".to_owned(), JsonValue::from(2_u32));
    data.insert("drop_params".to_owned(), JsonValue::Bool(true));
    let prepared = prepare(&caller, &original, &data).unwrap();
    let fields = prepared.request.passthrough;
    assert_eq!(fields["api_version"], "v2");
    assert_eq!(fields["ttl"], 2_u64);
    assert_eq!(fields["drop_params"], true);
    assert_eq!(fields["stream_chunk_size"], 4_u64);
    assert_eq!(fields["allowed_openai_params"][0_usize], "seed");
    assert_eq!(fields["headers"]["x-demo"], "yes");
    assert!(prepared.request.fallbacks.is_some());
    assert_eq!(fields.len(), 6);
}

#[rstest]
#[case::cache("caching", "false")]
#[case::fallback("context_window_fallback_dict", r#"{"demo":"large"}"#)]
#[case::retries("max_retries", "0")]
#[case::delay("mock_delay", "0")]
#[case::timeout("mock_timeout", "true")]
fn rejects_call_controls(#[case] field: &str, #[case] value: &str) {
    let source = format!(r#"{{"model":"demo","messages":[],"{field}":{value}}}"#);
    let original = serde_json::from_str(&source).unwrap();
    let data = serde_json::from_str(&source).unwrap();
    let failure = provider_request(&original, &data).unwrap_err();
    assert!(matches!(failure, ExecutionError::Parameter { name } if name == field));
}

#[test]
fn excludes_call_kwargs() {
    let source = r#"{
        "model":"demo","messages":[],"custom":"keep",
        "caching":null,"max_retries":null,"context_window_fallback_dict":null,
        "mock_delay":null,"mock_timeout":null,"num_retries":null,"stream_timeout":null,
        "litellm_call_id":"internal","litellm_logging_obj":{},"litellm_router":{},
        "_litellm_messages_presanitized":true,"_skip_mcp_handler":true,
        "is_async":true,"context_management":{},"user_api_key_auth":{},"custom_llm_provider":"openai",
        "litellm_params":{},"cache_key":"private","client_secret":"private",
        "guardrails":["redact"],"retry_strategy":"fixed","model_info":{"id":"internal"}
    }"#;
    let original = serde_json::from_str(source).unwrap();
    let data = serde_json::from_str(source).unwrap();
    let request = provider_request(&original, &data).unwrap();
    assert_eq!(request.passthrough.len(), 2);
    let body = serde_json::to_value(request).unwrap();
    let expected = serde_json::from_str::<JsonValue>(
        r#"{"model":"demo","messages":[],"stream":false,"custom":"keep","context_management":{}}"#,
    )
    .unwrap();
    assert_eq!(body, expected);
}

#[test]
fn execution_debug_is_private() {
    let source = serde_json::from_str::<bool>(r#""private body""#).unwrap_err();
    let failure = ExecutionError::Encode(source);
    assert_eq!(format!("{failure:?}"), "could not encode the chat request");
}

#[test]
fn invalid_tag_filtering() {
    let source = r#"{"messages":[],"enable_tag_filtering":1}"#;
    let original = serde_json::from_str(source).unwrap();
    let data = serde_json::from_str(source).unwrap();
    let failure = provider_request(&original, &data).unwrap_err();
    assert!(matches!(
        failure,
        ExecutionError::Parameter {
            name: "enable_tag_filtering"
        }
    ));
}

#[test]
fn rejects_bad_headers() {
    let source = r#"{"model":"demo","messages":[],"headers":{"x-demo":9}}"#;
    let original = serde_json::from_str(source).unwrap();
    let data = serde_json::from_str(source).unwrap();
    let failure = provider_request(&original, &data).unwrap_err();
    assert!(matches!(failure, ExecutionError::Request { name, .. } if name == "headers"));
    let extra =
        serde_json::from_str(r#"{"model":"demo","messages":[],"extra_headers":{"x-demo":false}}"#)
            .unwrap();
    let error = provider_request(&original, &extra).unwrap_err();
    assert!(matches!(error,ExecutionError::Request {name,..} if name == "extra_headers"));
}

#[test]
fn allows_only_admitted_mocks() {
    let source =
        r#"{"messages":[],"mock_response":"ok","mock_tool_calls":[],"enable_tag_filtering":true}"#;
    let original = serde_json::from_str(source).unwrap();
    let data = serde_json::from_str(source).unwrap();
    let allowed = provider_request(&original, &data).unwrap();
    assert_eq!(allowed.passthrough.len(), 2);
    assert_eq!(allowed.passthrough["mock_response"], "ok");
    assert!(allowed.passthrough.contains_key("mock_tool_calls"));
    let stripped = serde_json::from_str(r#"{"messages":[]}"#).unwrap();
    let denied = provider_request(&original, &stripped).unwrap();
    assert!(denied.passthrough.is_empty());
}

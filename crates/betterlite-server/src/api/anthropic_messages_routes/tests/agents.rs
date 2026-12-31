use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{Method, StatusCode};
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_native_execute::{
    error::MessagesExecuteError, seams::PreRequestHook,
};
use betterlite_core::routes::CallType;
use betterlite_http_fixture::{
    reply::reply,
    server::{Serving, serve},
};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::{
    RequestMap,
    hooks::{DeploymentHook, HookError},
};
use rstest::rstest;
use tower::ServiceExt as _;

use super::support::{
    DispatchReply, FakeHooks, FakeRouting, harness_with, hidden, message_body, messages_body,
    new_events, request, send, settings,
};
use crate::auth_context::testing::caller_through_key_stage;
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app, posted};
use crate::state::sdk_callbacks::list::SdkCallbackEntry;

#[rstest]
#[case::by_name("support", "agent-1", StatusCode::OK)]
#[case::by_id("agent-1", "agent-1", StatusCode::OK)]
#[case::denied("support", "other", StatusCode::FORBIDDEN)]
#[case::unknown("missing", "agent-1", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn messages_agent_access(
    #[case] agent: &str,
    #[case] grant: &str,
    #[case] status: StatusCode,
) {
    let events = new_events();
    let harness = harness_with(
        DispatchReply::Message {
            body: message_body("support"),
            hidden: hidden(),
        },
        FakeHooks::passthrough(Arc::clone(&events)),
        settings(&events),
        Some(Arc::new(FakeRouting { recognized: false })),
        None,
    );
    let upstream = agent_server();
    let row = agent_row(upstream.address);
    harness.server.shared.agents.registry.register_agent(row);
    let mut data = messages_body(None);
    data.insert(
        "model".to_owned(),
        JsonValue::String(format!("a2a/{agent}")),
    );
    let caller = caller_through_key_stage(&format!(
        r#"{{"object_permission":{{"object_permission_id":"permission","agents":["{grant}"]}}}}"#
    ));
    let mut asked = request(Method::POST, "/v1/messages", Some(&data), false);
    asked.extensions_mut().insert(caller);
    let answer = send(&harness.router(), asked).await;
    assert_eq!(answer.status, status, "{}", answer.text());
    assert!(harness.dispatch.calls().is_empty());
    let result = upstream.finish();
    if status == StatusCode::OK {
        assert!(answer.text().contains("agent answer"));
        let sent = result.unwrap();
        assert!(sent.head.contains("Bearer sk-registry"));
        assert!(sent.body.contains("message/send"));
    } else {
        assert!(result.is_err());
    }
}

fn agent_row(address: SocketAddr) -> AgentResponse {
    let source = format!(
        r#"{{"agent_id":"agent-1","agent_name":"support","agent_card_params":{{"url":"http://{address}/agent/"}},"litellm_params":{{"api_key":"sk-registry","headers":{{"x-agent":"support"}}}}}}"#
    );
    serde_json::from_str(&source).unwrap()
}

fn agent_server() -> Serving {
    let answer = r#"{"jsonrpc":"2.0","id":"rpc1","result":{"kind":"message","parts":[{"kind":"text","text":"agent answer"}]}}"#;
    let response = reply("200 OK", &[("content-type", "application/json")], answer);
    serve(response, Duration::ZERO).unwrap()
}

#[rstest]
#[case::complete(false, r#""guide the answer""#)]
#[case::stream(true, r#"[{"type":"text","text":"guide the answer"}]"#)]
#[tokio::test]
async fn messages_registry_only_agent(#[case] stream: bool, #[case] system: &str) {
    let upstream = agent_server();
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    state
        .shared
        .agents
        .registry
        .register_agent(agent_row(upstream.address));
    let body = r#"{"model":"a2a/support","messages":[{"role":"user","content":"hello"},{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"calculate","input":{}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"42"}]}],"max_tokens":12}"#;
    let asked = body.replacen(
        '{',
        &format!(r#"{{"stream":{stream},"system":{system},"#),
        1,
    );
    let answer = app.oneshot(posted("/v1/messages", &asked)).await.unwrap();
    let status = answer.status();
    let bytes = to_bytes(answer.into_body(), 1_000_000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
    assert!(text.contains("agent answer"), "{text}");
    assert_eq!(text.contains("message_stop"), stream);
    if !stream {
        let response: JsonValue = serde_json::from_str(&text).unwrap();
        assert!(response["usage"]["input_tokens"].as_u64().unwrap() > 0);
        assert!(response["usage"]["output_tokens"].as_u64().unwrap() > 0);
    }
    let sent = upstream.finish().unwrap();
    assert!(sent.line.starts_with("POST /agent "));
    assert!(sent.body.contains("message/send"));
    assert!(sent.head.contains("Bearer sk-registry"));
    assert!(sent.head.contains("x-agent: support"));
    assert!(sent.body.contains("tool: 42"), "{}", sent.body);
    assert!(
        sent.body.contains("system: guide the answer\\nuser: hello"),
        "{}",
        sent.body
    );
    drain_tasks(&state).await;
}

#[tokio::test]
async fn messages_agent_http_error() {
    let response = reply(
        "429 Too Many Requests",
        &[("content-type", "application/json")],
        "{}",
    );
    let upstream = serve(response, Duration::ZERO).unwrap();
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    state
        .shared
        .agents
        .registry
        .register_agent(agent_row(upstream.address));
    let body =
        r#"{"model":"a2a/support","messages":[{"role":"user","content":"start"}],"max_tokens":12}"#;
    let answer = app.oneshot(posted("/v1/messages", body)).await.unwrap();
    assert_eq!(answer.status(), StatusCode::TOO_MANY_REQUESTS);
    upstream.finish().unwrap();
    drain_tasks(&state).await;
}

struct DenyAgent;
impl CallbackLogger for DenyAgent {
    fn callback_name(&self) -> &str {
        "deny_agent"
    }
}
#[async_trait]
impl DeploymentHook for DenyAgent {
    async fn pre_call_deployment_hook(
        &self,
        request: &mut RequestMap,
        call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        assert!(matches!(call_type, Some(CallType::AnthropicMessages)));
        assert!(request.contains_key("api_base"));
        Err(HookError::Failed {
            hook: "deny_agent".to_owned(),
            message: "blocked by deployment".to_owned(),
        })
    }
}

struct AgentInstructions;
#[async_trait]
impl PreRequestHook for AgentInstructions {
    fn callback_name(&self) -> &str {
        "agent_instructions"
    }

    async fn pre_request(
        &self,
        model: &str,
        _messages: &[Json],
        kwargs: &mut RequestMap,
    ) -> Result<Option<RequestMap>, MessagesExecuteError> {
        assert_eq!(model, "a2a/support");
        kwargs.insert(
            "system".to_owned(),
            Json::Text("entry instructions".to_owned()),
        );
        Ok(None)
    }
}

#[rstest]
#[case::blocked(true)]
#[case::entra(false)]
#[tokio::test]
async fn messages_agent_hooks_and_auth(#[case] deny: bool) {
    let upstream = agent_server();
    let (app, state, _logging) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    let mut row = agent_row(upstream.address);
    let credentials = r#"{"azure_ad_token":"fresh-token","headers":{"Authorization":"Bearer stale-token","X-Agent":"included"}}"#;
    row.litellm_params = Some(serde_json::from_str(credentials).unwrap());
    state.shared.agents.registry.register_agent(row);
    let hook: Arc<dyn DeploymentHook> = Arc::new(DenyAgent);
    let entry = SdkCallbackEntry {
        name: "agent_instructions".to_owned(),
        deployment: deny.then_some(hook),
        agentic: None,
        pre_request: Some(Arc::new(AgentInstructions)),
        search: None,
    };
    state
        .sdk_callbacks
        .replace("agent_instructions", Some(entry))
        .unwrap();
    let body =
        r#"{"model":"a2a/support","messages":[{"role":"user","content":"start"}],"max_tokens":12}"#;
    let answer = app.oneshot(posted("/v1/messages", body)).await.unwrap();
    let status = answer.status();
    let bytes = to_bytes(answer.into_body(), 1_000_000).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    drain_tasks(&state).await;
    if deny {
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
        assert!(text.contains("blocked by deployment"), "{text}");
        assert!(upstream.finish().is_err());
    } else {
        assert_eq!(status, StatusCode::OK, "{text}");
        let sent = upstream.finish().unwrap();
        assert!(sent.body.contains("system: entry instructions"));
        assert!(sent.head.contains("Bearer fresh-token"));
        assert!(!sent.head.contains("stale-token"));
        assert!(sent.head.contains("x-agent: included"));
    }
}

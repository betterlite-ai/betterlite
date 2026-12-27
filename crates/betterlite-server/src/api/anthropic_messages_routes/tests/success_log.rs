#![cfg(test)]

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::proxy_logging::adapters::prompt_cache::prompt_cache_hook;
use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use betterlite_anthropic::cache_plan::parse_prompt;
use betterlite_anthropic::cache_prediction_targets::scope::cache_scope;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::cache_observer::CacheObservation;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::Utc;
use rstest::rstest;

use super::support::{
    Answer, CALL_ID, DispatchReply, Harness, auth_config, config, harness, hidden, message_body,
    messages_body, request, send,
};
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::routes::anthropic_messages::gateway::GatewayMessagesDispatch;
use crate::routes::anthropic_messages::routes;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

struct Recorded {
    event: Arc<LoggerEvent>,
    call: Arc<SuccessCall>,
}

#[derive(Default)]
pub(crate) struct Recorder {
    calls: Mutex<Vec<Recorded>>,
}

impl Recorder {
    fn only_call(&self) -> Recorded {
        let mut calls = self.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        calls.pop().unwrap()
    }
}

#[async_trait]
impl CallbackLogger for Recorder {
    fn callback_name(&self) -> &'static str {
        "messages_recorder"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.calls.lock().unwrap().push(Recorded { event, call });
        Ok(())
    }
}

async fn dispatched(fixture: &Harness, data: &JsonMap) -> Answer {
    let incoming = request(Method::POST, MESSAGES_PATH, Some(data), true);
    let response = send(&fixture.router(), incoming).await;
    drain_tasks(&fixture.server).await;
    response
}

fn full_reply() -> DispatchReply {
    let mut fields = hidden();
    fields.insert("cache_hit".to_owned(), JsonValue::Bool(true));
    DispatchReply::Message {
        body: provider_body(),
        hidden: fields,
    }
}

#[rstest]
#[case::ordinary(false)]
#[case::deferred(true)]
#[tokio::test]
async fn messages_success_log_once_with_original_reply(#[case] guarded: bool) {
    let fixture = harness(full_reply());
    guard_post_call(&fixture.server.shared.proxy_logging, guarded);
    let mut changed = message_body("changed");
    changed.insert("id".to_owned(), JsonValue::String("rewritten".to_owned()));
    *fixture.hooks.override_body.lock().unwrap() = Some(changed);
    let answer = dispatched(&fixture, &messages_body(None)).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()["id"], "rewritten");
    let calls = fixture.recorder.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].event.payload.litellm_call_id.as_deref(),
        Some(CALL_ID)
    );
    assert!(calls[0].call.upstream.is_none());
    assert_eq!(
        calls[0].call.call_details.get("cache_hit"),
        Some(&Json::Bool(true))
    );
    assert!(answer.json().get("_hidden_params").is_none());
    let Json::Object(fields) = &calls[0].call.response else {
        panic!("expected a logged chat response");
    };
    assert_eq!(fields.get("id"), Some(&Json::Text("msg_1".to_owned())));
    assert!(fields.contains_key("choices"));
}

#[rstest]
#[case::unguarded(false, 1)]
#[case::guarded(true, 0)]
#[tokio::test]
async fn messages_success_log_hook_failure_drops_only_deferred_log(
    #[case] guarded: bool,
    #[case] expected: usize,
) {
    let fixture = harness(full_reply());
    guard_post_call(&fixture.server.shared.proxy_logging, guarded);
    fixture.hooks.reject_success.store(true, Ordering::Relaxed);
    let answer = dispatched(&fixture, &messages_body(Some(false))).await;
    assert_ne!(answer.status, StatusCode::OK);
    assert_eq!(fixture.recorder.calls.lock().unwrap().len(), expected);
}

#[tokio::test]
async fn messages_success_log_skips_a_failed_call() {
    let fixture = harness(DispatchReply::Ordinary {
        status: Some(500),
        message: "provider failed",
        timeout: None,
    });
    let answer = dispatched(&fixture, &messages_body(None)).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(fixture.recorder.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn messages_success_log_leaves_streams_to_the_stream_exit() {
    let fixture = harness(DispatchReply::Stream {
        items: vec![StreamItem::Text(
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_owned(),
        )],
        hidden: hidden(),
    });
    let answer = dispatched(&fixture, &messages_body(Some(true))).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(fixture.recorder.calls.lock().unwrap().is_empty());
}

fn provider_body() -> JsonMap {
    let mut body = message_body("claude-3-haiku-20240307");
    body.insert("stop_sequence".to_owned(), JsonValue::Null);
    body
}

fn install_gateway(fixture: &mut Harness, server: &ServerState) {
    let gateway = GatewayMessagesDispatch::new(
        server,
        Arc::from(Vec::new()),
        Arc::new(|| Utc::now().fixed_offset()),
    );
    let services = Arc::get_mut(&mut fixture.services).unwrap();
    Arc::get_mut(&mut services.pipeline).unwrap().calls.dispatch = Arc::new(gateway);
}

fn gateway_data(model: &str, base: &str) -> JsonMap {
    let mut data = messages_body(None);
    data.insert(
        "api_key".to_owned(),
        JsonValue::String("sk-provider".to_owned()),
    );
    data.insert("api_base".to_owned(), JsonValue::String(base.to_owned()));
    data.insert("model".to_owned(), JsonValue::String(model.to_owned()));
    data
}

fn cache_creation_reply() -> String {
    let mut body = provider_body();
    body["usage"]["cache_creation_input_tokens"] = JsonValue::from(100_i64);
    body["usage"]["cache_creation"] =
        serde_json::from_str(r#"{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":0}"#)
            .unwrap();
    serde_json::to_string(&body).unwrap()
}

#[tokio::test]
async fn messages_success_log_native_includes_the_upstream_exchange() {
    let model = "claude-3-haiku-20240307";
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            &cache_creation_reply(),
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let mut data = gateway_data(&format!("anthropic/{model}"), &base);
    data["messages"][0]["content"] = serde_json::from_str(
        r#"[{"type":"text","text":"hello","cache_control":{"type":"ephemeral"}}]"#,
    )
    .unwrap();
    let mut fixture = harness(full_reply());
    let server = Arc::clone(&fixture.server);
    install_gateway(&mut fixture, &server);
    let answer = dispatched(&fixture, &data).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    let sent = upstream.finish().unwrap();
    let Recorded { event, mut call } = fixture.recorder.only_call();
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some(CALL_ID));
    assert!(matches!(
        call.call_details.get("first_api_call_start_time"),
        Some(Json::Text(_))
    ));
    let pair = Arc::make_mut(Arc::make_mut(&mut call).upstream.as_mut().unwrap());
    assert_eq!(pair.request.url.as_str(), format!("{base}/v1/messages"));
    assert_eq!(pair.request.body, sent.body.as_bytes());
    assert_eq!(pair.status_code, 200);
    // The observer accepts only the native HTTPS origin. The local fixture supplies its response.
    pair.request.url = "https://api.anthropic.com/v1/messages".parse().unwrap();
    let prefix = parse_prompt(&sent.body).unwrap();
    let scope = cache_scope("caller-1", "deployment-1", "sk-provider", model);
    assert_cache_creation(&server, &scope, &prefix.fingerprint, event, call).await;
}

async fn assert_cache_creation(
    server: &ServerState,
    scope: &str,
    fingerprint: &str,
    event: Arc<LoggerEvent>,
    call: Arc<SuccessCall>,
) {
    let cache = server.shared.proxy_logging.internal_usage_cache();
    let hook = prompt_cache_hook(Arc::clone(&cache));
    hook.async_log_success_call(event, call).await.unwrap();
    let key = format!("prompt-cache-observation:{scope}:{fingerprint}");
    let stored = cache.async_get_cache(&key, true).await.unwrap();
    let observation: CacheObservation =
        serde_json::from_value(serde_json::to_value(stored).unwrap()).unwrap();
    assert_eq!(observation.fingerprint, fingerprint);
    assert_eq!(observation.cached_tokens, 100);
}

#[tokio::test]
async fn messages_success_log_bridge_uses_the_served_message_without_an_exchange() {
    let chat = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1730000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"bridged"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#;
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], chat),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let loaded = config(&format!(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {base}\n      api_key: sk-provider\n"
    ));
    let mut fixture = harness(full_reply());
    install_gateway(&mut fixture, &state_for(&loaded));
    let answer = dispatched(&fixture, &gateway_data("openai/gpt-4o-mini", &base)).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    assert_eq!(answer.json()["content"][0]["text"], "bridged");
    assert!(
        upstream
            .finish()
            .unwrap()
            .line
            .contains("/chat/completions")
    );
    let calls = fixture.recorder.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].event.payload.litellm_call_id.as_deref(),
        Some(CALL_ID)
    );
    assert!(calls[0].call.upstream.is_none());
    let logged: JsonValue = serde_json::to_value(&calls[0].call.response).unwrap();
    assert_eq!(logged["choices"][0]["message"]["content"], "bridged");
}

#[tokio::test]
async fn messages_success_log_server_mount_preserves_authentication() {
    let fixture = harness(full_reply());
    let incoming = request(
        Method::POST,
        MESSAGES_PATH,
        Some(&messages_body(None)),
        false,
    );
    let answer = send(&routes(&fixture.server), incoming).await;
    assert_eq!(answer.status, StatusCode::UNAUTHORIZED);
    drain_tasks(&fixture.server).await;
    assert!(fixture.recorder.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn messages_success_log_missing_wiring_fails_closed() {
    let mut loaded = auth_config();
    loaded.sections.service_callback.log_level = "unknown-level".to_owned();
    let server = state_for(&loaded);
    let incoming = request(
        Method::POST,
        MESSAGES_PATH,
        Some(&messages_body(None)),
        true,
    );
    let answer = send(&routes(&server), incoming).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    drain_tasks(&server).await;
}

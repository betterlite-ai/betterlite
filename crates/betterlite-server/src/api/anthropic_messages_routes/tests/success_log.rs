#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::Utc;
use rstest::rstest;

use super::support::{
    Answer, CALL_ID, DispatchReply, Harness, harness, hidden, message_body, messages_body, request,
    send,
};
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::app::inference::success_logging::tests::guarded::guard_post_call;
use crate::routes::anthropic_messages::gateway::GatewayMessagesDispatch;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::stream_chunks::StreamItem;

struct Recorded {
    id: Option<String>,
    call: Arc<SuccessCall>,
}

#[derive(Default)]
pub(super) struct Recorder {
    calls: Mutex<Vec<Recorded>>,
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
        self.calls.lock().unwrap().push(Recorded {
            id: event.payload.litellm_call_id.clone(),
            call,
        });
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
    assert_eq!(calls[0].id.as_deref(), Some(CALL_ID));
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
    *fixture.hooks.reject_success.lock().unwrap() = true;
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

#[tokio::test]
async fn messages_success_log_native_includes_the_upstream_exchange() {
    let upstream = serve(
        reply(
            "201 Created",
            &[("content-type", "application/json")],
            &serde_json::to_string(&provider_body()).unwrap(),
        ),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", upstream.address);
    let mut fixture = harness(full_reply());
    let gateway = GatewayMessagesDispatch::new(
        &fixture.server,
        Arc::from(Vec::new()),
        Arc::new(|| Utc::now().fixed_offset()),
    );
    let services = Arc::get_mut(&mut fixture.services).unwrap();
    Arc::get_mut(&mut services.pipeline).unwrap().calls.dispatch = Arc::new(gateway);
    let mut data = messages_body(None);
    data.insert(
        "api_key".to_owned(),
        JsonValue::String("sk-provider".to_owned()),
    );
    data.insert("api_base".to_owned(), JsonValue::String(base.clone()));
    data.insert(
        "model".to_owned(),
        JsonValue::String("anthropic/claude-3-haiku-20240307".to_owned()),
    );
    let answer = dispatched(&fixture, &data).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text());
    let sent = upstream.finish().unwrap();
    let calls = fixture.recorder.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id.as_deref(), Some(CALL_ID));
    let exchange = calls[0].call.upstream.as_ref().unwrap();
    assert_eq!(exchange.status_code, 201);
    assert_eq!(exchange.request.url.as_str(), format!("{base}/v1/messages"));
    assert_eq!(exchange.request.body, sent.body.as_bytes());
}

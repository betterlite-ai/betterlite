use std::sync::Arc;
use std::time::Duration;

use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::*;
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::api::anthropic_messages_routes::state::MessagesSettings;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

const START_FRAME: &str =
    "event: message_start\ndata: {\"type\":\"message_start\",\"usage\":{\"total_tokens\":2}}\n\n";
const DELTA_FRAME: &str =
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"total_tokens\":2}}\n\n";

fn stream_reply() -> DispatchReply {
    DispatchReply::Stream {
        items: vec![
            StreamItem::Text(START_FRAME.to_owned()),
            StreamItem::Text(DELTA_FRAME.to_owned()),
        ],
        hidden: hidden(),
    }
}

async fn answer_stream(harness: &Harness) -> Answer {
    let answer = send(
        &harness.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(Some(true))),
            true,
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    answer
}

fn strip_config(events: &Events) -> MessagesSettings {
    let mut settings = settings(events);
    settings.strip_anthropic_total_tokens = true;
    settings
}

#[tokio::test]
async fn stream_answers_with_sse_headers() {
    let harness = harness(stream_reply());
    let answer = answer_stream(&harness).await;
    assert!(
        answer.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert_eq!(answer.headers["cache-control"], "no-cache");
    assert_eq!(answer.headers["x-accel-buffering"], "no");
    assert_eq!(answer.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(answer.headers["x-litellm-response-cost"], "0.5");
    let text = answer.text();
    assert!(text.contains("message_start"));
    assert!(text.contains("message_delta"));
    assert_eq!(harness.hooks.headers_body(), Some(false));
    let events = recorded(&harness.events);
    assert_eq!(events.len(), 5);
    assert_eq!(events[0], "pre_call");
    assert!(events[1..3].contains(&"during".to_owned()));
    assert!(events[1..3].contains(&"dispatch".to_owned()));
    assert_eq!(events[3], "status:success");
    assert_eq!(events[4], "headers:false");
}

#[tokio::test]
async fn stream_restamps_pre_rewrite_client_model() {
    let mut event = JsonObject::new();
    event.insert("type".to_owned(), Json::Text("message_start".to_owned()));
    let message = JsonObject::from([("model".to_owned(), Json::Text("resolved-model".to_owned()))]);
    event.insert("message".to_owned(), Json::Object(message));
    let events = new_events();
    let harness = harness_with(
        DispatchReply::Stream {
            items: vec![StreamItem::Chunk(StreamChunk {
                body: event,
                kind: ChunkKind::Plain,
                hidden: JsonObject::new(),
            })],
            hidden: hidden(),
        },
        FakeHooks::passthrough(Arc::clone(&events)),
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    );
    let mut request = request(
        Method::POST,
        MESSAGES_PATH,
        Some(&messages_body(Some(true))),
        true,
    );
    request.extensions_mut().insert(Markers {
        normalized: false,
        resolved: false,
        client_model: Some("client-alias".to_owned()),
    });
    let answer = send(&harness.router(), request).await;
    assert_eq!(answer.status, StatusCode::OK);
    let text = answer.text();
    let payload = text.strip_prefix("data: ").unwrap().trim_end();
    let decoded: JsonValue = serde_json::from_str(payload).unwrap();
    assert_eq!(decoded["message"]["model"], "client-alias");
}

#[tokio::test]
async fn strip_does_not_touch_streams() {
    let events = new_events();
    let kept = harness_with(
        stream_reply(),
        FakeHooks::passthrough(Arc::clone(&events)),
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    );
    let kept_answer = answer_stream(&kept).await;

    let strip_events = new_events();
    let stripped = harness_with(
        stream_reply(),
        FakeHooks::passthrough(Arc::clone(&strip_events)),
        strip_config(&strip_events),
        None,
        Some("messages-test".to_owned()),
    );
    let stripped_answer = answer_stream(&stripped).await;
    assert_eq!(kept_answer.text(), stripped_answer.text());
    assert!(stripped_answer.text().contains("message_start"));
    assert!(stripped_answer.text().contains("message_delta"));
}

fn keepalive_settings(events: &Events) -> MessagesSettings {
    let config = config(
        "general_settings:\n  master_key: sk-route-test\n  enable_claude_code_gateway: true\n\
         litellm_settings:\n  sse_keepalive_ping_interval_seconds: 1\n",
    );
    settings_from(&config, events)
}

#[tokio::test(start_paused = true)]
async fn keepalive_pings_before_the_first_event() {
    let events = new_events();
    let reply = DispatchReply::Delayed {
        item: StreamItem::Text(START_FRAME.to_owned()),
        delay: Duration::from_secs(2),
        hidden: hidden(),
    };
    let harness = harness_with(
        reply,
        FakeHooks::passthrough(Arc::clone(&events)),
        keepalive_settings(&events),
        None,
        Some("messages-test".to_owned()),
    );
    let answer = answer_stream(&harness).await;
    let text = answer.text();
    assert!(text.contains(": ping"), "the stream carried no keepalive");
    assert!(text.contains("message_start"));
    assert!(
        answer.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
}

#[test]
fn keepalive_config_keeps_the_setting() {
    let events = new_events();
    let settings = keepalive_settings(&events);
    assert!(settings.keepalive.is_some());
}

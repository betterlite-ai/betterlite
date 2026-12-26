use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use axum::http::{HeaderMap, Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::support::*;
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::api::anthropic_messages_routes::hooks::{
    MessagesHooks as _, PassThroughHooks, SuccessfulCall,
};
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::pre_call::route_type::RouteType;

fn message_reply(model: &str) -> DispatchReply {
    DispatchReply::Message {
        body: message_body(model),
        hidden: hidden(),
    }
}

async fn answer_message(harness: &Harness) -> Answer {
    let answer = send(
        &harness.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    answer
}

#[tokio::test]
async fn pipeline_runs_in_order() {
    let harness = harness(message_reply("gpt-4o"));
    let answer = answer_message(&harness).await;
    assert_eq!(answer.json()["model"], "messages-test");
    let events = recorded(&harness.events);
    assert_eq!(events.len(), 6);
    assert_eq!(events[0], "pre_call");
    assert!(events[1..3].contains(&"during".to_owned()));
    assert!(events[1..3].contains(&"dispatch".to_owned()));
    assert_eq!(events[3], "status:success");
    assert_eq!(events[4], "success");
    assert_eq!(events[5], "headers:true");
    assert_eq!(harness.hooks.headers_body(), Some(true));
    let calls = harness.pre_call.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].route_type, RouteType::AnthropicMessages);
    assert_eq!(calls[0].version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(calls[0].model, None);
    assert_eq!(calls[0].data, messages_body(None));
}

#[tokio::test]
async fn pipeline_waits_for_during_hook_and_dispatch() {
    let events = new_events();
    let hooks = FakeHooks::new(
        Arc::clone(&events),
        DuringReply::Delayed(Duration::from_millis(20)),
    );
    let harness = harness_with(
        message_reply("gpt-4o"),
        hooks,
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    );

    let answer = answer_message(&harness).await;

    assert_eq!(answer.status, StatusCode::OK);
    let completed = recorded(&events);
    let during_done = completed
        .iter()
        .position(|event| event == "during:done")
        .expect("the during-call hook must finish");
    let success = completed
        .iter()
        .position(|event| event == "status:success")
        .expect("the call must reach its success status");
    assert!(during_done < success);
}

#[tokio::test]
async fn message_answers_with_restamped_model_and_headers() {
    let harness = harness(message_reply("gpt-4o"));
    let answer = answer_message(&harness).await;
    let body = answer.json();
    assert_eq!(body["model"], "messages-test");
    assert_eq!(body["usage"]["total_tokens"], 2_i64);
    assert_eq!(body["metadata"]["usage"]["total_tokens"], 9_i64);
    assert_eq!(body["stop_reason"], "end_turn");
    assert_eq!(answer.headers["x-litellm-call-id"], CALL_ID);
    assert_eq!(answer.headers["x-litellm-model-id"], "model_hidden");
    assert_eq!(answer.headers["x-litellm-key-spend"], "0.5");
    assert_eq!(answer.headers["x-litellm-response-cost"], "0.5");
    assert_eq!(
        answer.headers["x-litellm-version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        answer.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
}

#[tokio::test]
async fn client_requested_model_marker_wins_over_rewritten_body() {
    let harness = harness(message_reply("resolved-model"));
    let mut request = request(
        Method::POST,
        MESSAGES_PATH,
        Some(&messages_body(None)),
        true,
    );
    request.extensions_mut().insert(Markers {
        normalized: false,
        resolved: false,
        client_model: Some("client-alias".to_owned()),
    });
    let answer = send(&harness.router(), request).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.json()["model"], "client-alias");
}

#[tokio::test]
async fn oversized_message_answers_with_bad_request_error() {
    let events = new_events();
    let config =
        config("general_settings:\n  master_key: sk-route-test\n  max_response_size_mb: 0\n");
    let settings = settings_from(&config, &events);
    let harness = harness_with(
        message_reply("gpt-4o"),
        FakeHooks::passthrough(Arc::clone(&events)),
        settings,
        None,
        Some("messages-test".to_owned()),
    );
    let answer = send(
        &harness.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert_eq!(answer.json()["error"]["type"], "invalid_request_error");
    assert!(answer.json()["error"].get("param").is_none());
    assert!(
        answer.json()["error"]["message"]
            .as_str()
            .unwrap()
            .contains("size")
    );
}

#[tokio::test]
async fn restamp_skips_attempted_fallbacks() {
    let mut reply_hidden = hidden();
    let mut additional = JsonMap::new();
    additional.insert(
        "x-litellm-attempted-fallbacks".to_owned(),
        JsonValue::from(1_i64),
    );
    reply_hidden.insert(
        "additional_headers".to_owned(),
        JsonValue::Object(additional),
    );
    let harness = harness(DispatchReply::Message {
        body: message_body("gpt-4o"),
        hidden: reply_hidden,
    });
    let answer = answer_message(&harness).await;
    assert_eq!(answer.json()["model"], "gpt-4o");
}

#[tokio::test]
async fn restamp_skips_model_router_calls() {
    let mut reply_hidden = hidden();
    reply_hidden.insert(
        "azure_model_router_selected_model".to_owned(),
        JsonValue::String("chat".to_owned()),
    );
    let harness = harness(DispatchReply::Message {
        body: message_body("gpt-4o"),
        hidden: reply_hidden,
    });
    let answer = answer_message(&harness).await;
    assert_eq!(answer.json()["model"], "gpt-4o");
}

#[tokio::test]
async fn restamp_skips_a_body_without_a_model() {
    let mut reply = message_body("gpt-4o");
    reply.remove("model");
    let harness = harness(DispatchReply::Message {
        body: reply,
        hidden: hidden(),
    });
    let answer = answer_message(&harness).await;
    assert!(answer.json().get("model").is_none());
}

fn stripped_harness(reply: DispatchReply, events: &Events) -> Harness {
    let mut settings = settings(events);
    settings.strip_anthropic_total_tokens = true;
    let hooks = FakeHooks::passthrough(Arc::clone(events));
    harness_with(
        reply,
        hooks,
        settings,
        None,
        Some("messages-test".to_owned()),
    )
}

#[tokio::test]
async fn strips_only_dictionary_usage() {
    let harness = harness(message_reply("gpt-4o"));
    let body = answer_message(&harness).await.json();
    assert_eq!(body["usage"]["total_tokens"], 2_i64);
    assert_eq!(body["metadata"]["usage"]["total_tokens"], 9_i64);

    let events = new_events();
    let stripped = stripped_harness(message_reply("gpt-4o"), &events);
    let stripped_body = answer_message(&stripped).await.json();
    assert!(stripped_body["usage"].get("total_tokens").is_none());
    assert_eq!(stripped_body["usage"]["input_tokens"], 1_i64);
    assert_eq!(stripped_body["metadata"]["usage"]["total_tokens"], 9_i64);
}

#[tokio::test]
async fn strip_leaves_missing_and_null_usage_alone() {
    let mut missing = message_body("gpt-4o");
    missing.remove("usage");
    let events = new_events();
    let harness = stripped_harness(
        DispatchReply::Message {
            body: missing,
            hidden: hidden(),
        },
        &events,
    );
    let body = answer_message(&harness).await.json();
    assert!(body.get("usage").is_none());

    let mut null_usage = message_body("gpt-4o");
    null_usage.insert("usage".to_owned(), JsonValue::Null);
    let null_events = new_events();
    let null_harness = stripped_harness(
        DispatchReply::Message {
            body: null_usage,
            hidden: hidden(),
        },
        &null_events,
    );
    let null_body = answer_message(&null_harness).await.json();
    assert!(null_body["usage"].is_null());
}

#[tokio::test(start_paused = true)]
async fn dispatch_failure_cancels_pending_hook() {
    let events = new_events();
    let hooks = FakeHooks::new(
        Arc::clone(&events),
        DuringReply::Delayed(Duration::from_secs(60)),
    );
    let fixture = harness_with(
        DispatchReply::Ordinary {
            status: Some(503),
            message: "unavailable",
            timeout: None,
        },
        hooks,
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    );
    let started = Instant::now();
    let answer = send(
        &fixture.router(),
        request(
            Method::POST,
            MESSAGES_PATH,
            Some(&messages_body(None)),
            true,
        ),
    )
    .await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(started.elapsed() < Duration::from_secs(60));
    let completed = recorded(&events);
    assert!(completed.contains(&"during".to_owned()));
    assert!(completed.contains(&"dispatch".to_owned()));
    assert!(!completed.contains(&"during:done".to_owned()));
    assert!(!completed.contains(&"status:success".to_owned()));
}

#[tokio::test]
async fn success_hook_body_is_processed() {
    let events = new_events();
    let fixture = stripped_harness(message_reply("upstream"), &events);
    let mut replacement = message_body("hook-model");
    replacement.insert("id".to_owned(), JsonValue::String("hook-id".to_owned()));
    replacement.insert(
        "_hidden_params".to_owned(),
        JsonValue::Object(JsonMap::new()),
    );
    *fixture.hooks.override_body.lock().unwrap() = Some(replacement);
    let answer = answer_message(&fixture).await;
    let body = answer.json();
    assert_eq!(body["id"], "hook-id");
    assert_eq!(body["model"], "messages-test");
    assert!(body.get("_hidden_params").is_none());
    assert!(body["usage"].get("total_tokens").is_none());
    assert_eq!(answer.headers["x-litellm-model-id"], "model_hidden");
    assert_eq!(fixture.hooks.headers_body(), Some(true));
}

#[tokio::test]
async fn pass_through_hooks_keep_the_body_and_add_no_headers() {
    let key = key();
    let mut data = messages_body(None);
    let body = message_body("gpt-4o");
    let returned = PassThroughHooks
        .post_call_success_hook(SuccessfulCall {
            key: &key,
            data: &mut data,
            route_type: ROUTE_TYPE,
            body: body.clone(),
        })
        .await
        .unwrap();
    assert_eq!(returned, body);
    let headers = PassThroughHooks
        .post_call_response_headers_hook(&key, &data, Some(&body), &HeaderMap::new())
        .await
        .unwrap();
    assert!(headers.is_none());
}

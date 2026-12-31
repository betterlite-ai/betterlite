use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use betterlite_http_fixture::{reply::reply, server::serve_each};
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::{ANSWER, parts};
use crate::routes::chat::chat_routes_with_call_id;
use crate::routes::chat::streaming::ChatCalls;
use crate::state::ServerState;

// a user turn before a system turn, in the order the caller sent them
const MIXED: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"u1"},{"role":"system","content":"s1"}]}"#;
const SENT_ORDER: [&str; 2] = ["u1", "s1"];
const SYSTEM_FIRST: [&str; 2] = ["s1", "u1"];
const AZURE: &str = "azure/up, api_version: '2024-06-01'";
const AZURE_TEXT: &str = "azure_text/up, api_version: '2024-06-01'";

// the part of the provider body this test reads: each message text in the order it was sent
#[derive(Deserialize)]
struct SentBody {
    messages: Vec<SentMessage>,
}

#[derive(Deserialize)]
struct SentMessage {
    content: String,
}

// one booted chat router, and the runtime_overrides of the same Shared a stored litellm_settings row writes to
fn booted(source: &str) -> (Router, Arc<RuntimeOverrides>) {
    let (config, executor, shared) = parts(source, &BTreeMap::new());
    let held = Arc::new(shared);
    let state = ServerState::new(&config, Arc::new(executor), Arc::clone(&held));
    let calls = ChatCalls::new(&config, Arc::clone(&state.executor), &state).unwrap();
    let router = chat_routes_with_call_id(Arc::new(calls), false).unwrap();
    (router, Arc::clone(&held.config_sync.runtime_overrides))
}

// stores the row, when there is one, on the running server and sends the next chat completion through the same router
async fn send_after(router: &Router, overrides: &RuntimeOverrides, stored: Option<&str>) {
    if let Some(row) = stored {
        overrides.set(
            "openai_system_messages_first",
            serde_json::from_str(row).unwrap(),
        );
    }
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(MIXED))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
}

// the startup value answers the first call, then each stored row answers the call after it, all on one router
#[rstest]
#[case::openai_stored_bools("openai/up", "false", SENT_ORDER, ("true", SYSTEM_FIRST), ("false", SENT_ORDER))]
#[case::openai_stored_false_over_config_true("openai/up", "true", SYSTEM_FIRST, ("false", SENT_ORDER), ("true", SYSTEM_FIRST))]
#[case::openai_stored_numbers("openai/up", "true", SYSTEM_FIRST, ("0", SENT_ORDER), ("1", SYSTEM_FIRST))]
#[case::openai_stored_text_false_is_truthy("openai/up", "false", SENT_ORDER, (r#""false""#, SYSTEM_FIRST), ("false", SENT_ORDER))]
#[case::openai_stored_empty_text_is_falsy("openai/up", "true", SYSTEM_FIRST, (r#""""#, SENT_ORDER), ("true", SYSTEM_FIRST))]
#[case::azure_stored_bools(AZURE, "false", SENT_ORDER, ("true", SYSTEM_FIRST), ("false", SENT_ORDER))]
#[case::azure_text_never_reorders(AZURE_TEXT, "true", SENT_ORDER, ("true", SENT_ORDER), ("1", SENT_ORDER))]
#[tokio::test]
async fn db_override_openai_system_messages_first_per_call(
    #[case] model: &str,
    #[case] configured: &str,
    #[case] startup_order: [&str; 2],
    #[case] first_row: (&str, [&str; 2]),
    #[case] second_row: (&str, [&str; 2]),
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let serving = serve_each(vec![answer; 3]).unwrap();
    let source = format!(
        "litellm_settings:\n  openai_system_messages_first: {configured}\nmodel_list:\n  - {{model_name: g, litellm_params: {{model: {model}, api_base: 'http://{}', api_key: own-key}}, model_info: {{id: dep-1}}}}\n",
        serving.address
    );
    let (router, overrides) = booted(&source);
    send_after(&router, &overrides, None).await;
    send_after(&router, &overrides, Some(first_row.0)).await;
    send_after(&router, &overrides, Some(second_row.0)).await;
    let sent = serving.finish().unwrap();
    let orders: Vec<Vec<String>> = sent
        .iter()
        .map(|request| {
            let body: SentBody = serde_json::from_str(&request.body).unwrap();
            body.messages
                .into_iter()
                .map(|message| message.content)
                .collect()
        })
        .collect();
    let expected: Vec<Vec<String>> = [startup_order, first_row.1, second_row.1]
        .iter()
        .map(|order| order.iter().map(|text| (*text).to_owned()).collect())
        .collect();
    assert_eq!(orders, expected);
}

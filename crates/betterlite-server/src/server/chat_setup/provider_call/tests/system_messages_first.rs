use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use betterlite_http_fixture::{reply::reply, server::serve};
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::{ANSWER, chat_calls};
use crate::routes::chat::chat_routes_with_call_id;

// a user turn before a system turn, in the order the caller sent them
const MIXED: &str =
    r#"{"model":"g","messages":[{"role":"user","content":"u1"},{"role":"system","content":"s1"}]}"#;
const SENT_ORDER: [&str; 2] = ["u1", "s1"];
const SYSTEM_FIRST: [&str; 2] = ["s1", "u1"];

// the part of the provider body this test reads: each message text in the order it was sent
#[derive(Deserialize)]
struct SentBody {
    messages: Vec<SentMessage>,
}

#[derive(Deserialize)]
struct SentMessage {
    content: String,
}

// the config value reaches the next chat completion, and a row stored after the router is built replaces it
#[rstest]
#[case::config_true("true", None, SYSTEM_FIRST)]
#[case::config_false("false", None, SENT_ORDER)]
#[case::stored_true_over_config_false("false", Some("true"), SYSTEM_FIRST)]
#[case::stored_false_over_config_true("true", Some("false"), SENT_ORDER)]
#[case::stored_text_false_is_truthy("false", Some(r#""false""#), SYSTEM_FIRST)]
#[case::stored_zero_is_falsy("true", Some("0"), SENT_ORDER)]
#[case::stored_empty_text_is_falsy("true", Some(r#""""#), SENT_ORDER)]
#[tokio::test]
async fn db_override_openai_system_messages_first_per_call(
    #[case] configured: &str,
    #[case] stored: Option<&str>,
    #[case] expected: [&str; 2],
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let serving = serve(answer, Duration::ZERO).unwrap();
    let source = format!(
        "litellm_settings:\n  openai_system_messages_first: {configured}\nmodel_list:\n  - {{model_name: g, litellm_params: {{model: openai/up, api_base: 'http://{}', api_key: own-key}}, model_info: {{id: dep-1}}}}\n",
        serving.address
    );
    let calls = Arc::new(chat_calls(&source, &BTreeMap::new()));
    let router = chat_routes_with_call_id(Arc::clone(&calls), false).unwrap();
    if let Some(row) = stored {
        calls.overrides.set(
            "openai_system_messages_first",
            serde_json::from_str(row).unwrap(),
        );
    }
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(MIXED))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let sent = serving.finish().unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: SentBody = serde_json::from_str(&sent.body).unwrap();
    let contents: Vec<String> = body
        .messages
        .into_iter()
        .map(|message| message.content)
        .collect();
    assert_eq!(contents, expected);
}

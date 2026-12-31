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

// Each step stores its row, if any, on the running server and then sends the next chat completion through the same router.
#[rstest]
#[case::openai_config_false("openai/up", "false", &[
    (None, SENT_ORDER),
    (Some("true"), SYSTEM_FIRST),
    (Some("false"), SENT_ORDER),
    (Some(r#""false""#), SYSTEM_FIRST),
    (Some("0"), SENT_ORDER),
])]
#[case::openai_config_true("openai/up", "true", &[
    (None, SYSTEM_FIRST),
    (Some("false"), SENT_ORDER),
    (Some(r#""""#), SENT_ORDER),
    (Some("1"), SYSTEM_FIRST),
])]
#[case::azure_config_false(AZURE, "false", &[(None, SENT_ORDER), (Some("true"), SYSTEM_FIRST)])]
#[case::azure_text_never_reorders(AZURE_TEXT, "true", &[(None, SENT_ORDER), (Some("true"), SENT_ORDER)])]
#[tokio::test]
async fn db_override_openai_system_messages_first_per_call(
    #[case] model: &str,
    #[case] configured: &str,
    #[case] steps: &[(Option<&str>, [&str; 2])],
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let serving = serve_each(vec![answer; steps.len()]).unwrap();
    let source = format!(
        "litellm_settings:\n  openai_system_messages_first: {configured}\nmodel_list:\n  - {{model_name: g, litellm_params: {{model: {model}, api_base: 'http://{}', api_key: own-key}}, model_info: {{id: dep-1}}}}\n",
        serving.address
    );
    let (router, overrides) = booted(&source);
    for (stored, _expected) in steps {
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
    let expected: Vec<Vec<String>> = steps
        .iter()
        .map(|(_stored, order)| order.iter().map(|text| (*text).to_owned()).collect())
        .collect();
    assert_eq!(orders, expected);
}

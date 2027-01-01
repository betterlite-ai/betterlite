#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_policy::policy_suggester::{SUGGEST_TEMPERATURE, suggest_tool};
use betterlite_server_ops::policy_catalog_routes::sdk::SdkSuggestModel;
use betterlite_server_ops::policy_catalog_routes::{PolicySuggestModel as _, SuggestModelRequest};
use rstest::rstest;
use uuid::Uuid;

use super::ChatSuggestModel;
use crate::app::inference::own_call_logging::tests::{Recorder, Seen, recorded};
use crate::app::inference::router_completion::tests::state_from;
use crate::routes::tests::snapshot_over;
use crate::state::ServerState;

const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const SELECTION: &str = r#"{"selected_templates":[{"template_id":"pii"}],"explanation":"pii"}"#;
const TOOL_ANSWER: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"select_policy_templates","arguments":"{\"selected_templates\":[{\"template_id\":\"pii\"}],\"explanation\":\"pii\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
const KEY_FAILURE: &str = r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error","code":"invalid_api_key"}}"#;

fn request() -> SuggestModelRequest {
    SuggestModelRequest {
        model: "openai/gpt-4o".to_owned(),
        system_prompt: "pick templates".to_owned(),
        user_prompt: "block pii".to_owned(),
        tool: suggest_tool(),
        temperature: SUGGEST_TEMPERATURE,
    }
}

// OPENAI_API_BASE and OPENAI_API_KEY, which litellm.acompletion reads for an openai model without a router
fn suggester(address: SocketAddr) -> (Arc<ServerState>, Arc<Recorder>, ChatSuggestModel) {
    let environment = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "fixture-key".to_owned()),
        ("OPENAI_API_BASE".to_owned(), format!("http://{address}/v1")),
    ]);
    let state = state_from("model_list: []\n", &environment);
    let seen = recorded(&state);
    let model = ChatSuggestModel::for_server(&state);
    (state, seen, model)
}

fn served_id(event: &Seen) -> Uuid {
    let Seen::Success(logged) = event else {
        panic!("expected a success, got {event:?}");
    };
    assert_eq!(logged.payload.call_type, "acompletion");
    assert!(!logged.litellm_metadata.contains_key("user_api_key_hash"));
    let id = Uuid::parse_str(logged.payload.litellm_call_id.as_deref().unwrap()).unwrap();
    assert_eq!(id.get_version_num(), 4_usize);
    id
}

#[tokio::test]
async fn suggest_model_served_suggestion_answers_the_tool_and_logs_one_success() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, TOOL_ANSWER), Duration::ZERO).unwrap();
    let (state, seen, model) = suggester(upstream.address);
    let answer = model.select_templates(&request()).await.unwrap();
    assert_eq!(answer.tool_arguments.as_deref(), Some(SELECTION));
    let events = seen.drained(&state).await;
    let [served] = events.as_slice() else {
        panic!("expected one success, got {events:?}");
    };
    served_id(served);
    let Seen::Success(logged) = served else {
        panic!("expected a success, got {served:?}");
    };
    assert_eq!(
        logged.payload.api_base,
        format!("http://{}/v1", upstream.address)
    );
    assert_eq!(logged.payload.total_tokens, 15_i64);
    let sent = upstream.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/chat/completions"));
    assert!(sent.head.to_lowercase().contains("bearer fixture-key"));
    assert!(sent.body.contains(r#""name":"select_policy_templates""#));
    assert!(!sent.body.contains("litellm_call_id"));
}

#[tokio::test]
async fn suggest_model_each_suggestion_logs_under_its_own_call_id() {
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_HEADERS, TOOL_ANSWER),
        reply("200 OK", &JSON_HEADERS, TOOL_ANSWER),
    ])
    .unwrap();
    let (state, seen, model) = suggester(upstream.address);
    model.select_templates(&request()).await.unwrap();
    model.select_templates(&request()).await.unwrap();
    let events = seen.drained(&state).await;
    let [first, second] = events.as_slice() else {
        panic!("expected two successes, got {events:?}");
    };
    assert_ne!(served_id(first), served_id(second));
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn suggest_model_upstream_failure_answers_an_error_and_logs_one_failure() {
    let upstream = serve(
        reply("401 Unauthorized", &JSON_HEADERS, KEY_FAILURE),
        Duration::ZERO,
    )
    .unwrap();
    let (state, seen, model) = suggester(upstream.address);
    let error = model.select_templates(&request()).await.unwrap_err();
    assert!(!error.message.is_empty());
    assert!(!error.message.contains("fixture-key"));
    let events = seen.drained(&state).await;
    let [Seen::Failure(failed)] = events.as_slice() else {
        panic!("expected one failure and no success, got {events:?}");
    };
    assert_eq!(failed.payload.call_type, "acompletion");
    let info = failed.payload.error_information.as_ref().unwrap();
    assert_eq!(
        info.error_class.as_ref().unwrap().as_deref(),
        Some("AuthenticationError")
    );
    assert_eq!(
        info.llm_provider.as_ref().unwrap().as_deref(),
        Some("openai")
    );
    assert_eq!(
        failed.payload.api_base,
        format!("http://{}/v1", upstream.address)
    );
    upstream.finish().unwrap();
}

#[rstest]
#[case::tools("openai/gpt-4o", Some("openai"), true)]
#[case::no_tools("openai/gpt-5-search-api", Some("openai"), false)]
#[tokio::test]
async fn suggest_model_supported_params_come_from_the_sdk_model(
    #[case] name: &str,
    #[case] provider: Option<&str>,
    #[case] tools: bool,
) {
    let (state, _seen, model) = suggester(SocketAddr::from(([127, 0, 0, 1], 9)));
    let listed = model.supported_params(name, provider).unwrap();
    assert_eq!(listed.iter().any(|param| param == "tools"), tools);
    let sdk = SdkSuggestModel::new(
        state.shared.http.clone(),
        BTreeMap::new(),
        &state.shared.model_cost,
    );
    assert_eq!(Some(listed), sdk.supported_params(name, provider));
}

#[tokio::test]
async fn server_suggestions_follow_a_swap_between_lookups() {
    let (state, _seen, model) = suggester(SocketAddr::from(([127, 0, 0, 1], 9)));
    assert_eq!(model.supported_params("my-chat", None), None);
    let store = &state.shared.model_cost;
    store.store(snapshot_over(
        r#"{"my-chat":{"litellm_provider":"openai"}}"#,
    ));
    store.store(Arc::default());
    let listed = model.supported_params("my-chat", None).unwrap();
    assert!(listed.iter().any(|name| name == "user"));
}

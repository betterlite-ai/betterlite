#![cfg(test)]

use betterlite_models::api_base_lookup::{ApiBaseHooks as _, LoginFreeProvider};

use super::{NoHooks, stream_state};
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

fn setup() -> StreamSetup {
    let mut request_data = IndexMap::new();
    request_data.insert(String::from("input"), Json::Text(String::from("hello")));
    StreamSetup {
        model: String::from("gpt-4o"),
        custom_llm_provider: String::from("openai"),
        litellm_metadata: None,
        request_data: Some(request_data),
        call_type: Some(String::from("responses")),
    }
}

#[test]
fn stream_state_carries_the_setup_and_starts_empty() {
    let state = stream_state(&setup());
    assert_eq!(state.model, "gpt-4o");
    assert_eq!(state.custom_llm_provider.as_deref(), Some("openai"));
    assert_eq!(
        state.request_data.get("input"),
        Some(&Json::Text(String::from("hello")))
    );
    assert_eq!(state.call_type.as_deref(), Some("responses"));
    assert_eq!(state.generated_content, "");
    assert_eq!(state.generated_tool_arguments, "");
    assert!(state.completed_response.is_none());
}

#[test]
fn the_stream_hooks_answer_neither_login_free_apis_nor_vertex_urls() {
    let hooks = NoHooks;
    assert_eq!(
        hooks.login_free_api_base(LoginFreeProvider::GithubCopilot),
        None
    );
    hooks
        .vertex_claude_url("us-central1", "project-a", "claude-a", false)
        .unwrap_err();
}

#![cfg(test)]

use super::stream_state;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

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
    let state = stream_state(&setup(), TaskTracker::new());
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
fn responses_replay_logs_a_hit() {
    let mut replay = setup();
    replay.custom_llm_provider = "cached_response".to_owned();
    let state = stream_state(&replay, TaskTracker::new());
    assert_eq!(state.completed_response_cache_hit, Some(true));
    let live = stream_state(&setup(), TaskTracker::new());
    assert_eq!(live.completed_response_cache_hit, None);
}

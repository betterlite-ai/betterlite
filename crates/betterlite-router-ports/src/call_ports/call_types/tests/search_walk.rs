#![cfg(test)]

use super::super::search::{SearchAdapter, ToolCall};
use super::super::search_walk::SearchSource;
use super::{
    Fake, RetryTool, assert_search_attempt, category_failure, search_adapter, startup_chains,
};
use crate::completion_ports::tests::applied::install_applied;
use betterlite_error::error::ErrorClass;
use betterlite_router::fallback_attempts::hops::HopSource as _;
use betterlite_router::search_tool_routing::entry::{
    SearchToolEntry, SearchToolList, SearchToolParams,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_types::ports::{Executor, Search as _};
use betterlite_sdk::router_completion::types::AttemptScope;
use rstest::rstest;
use std::sync::{Arc, Mutex};

#[rstest]
#[case::ordinary("fallbacks", None)]
#[case::window(
    "context_window_fallbacks",
    Some(category_failure("context_window_fallbacks"))
)]
#[tokio::test]
async fn search_uses_live_chains(#[case] field: &str, #[case] failure: Option<ErrorClass>) {
    let adapter = search_adapter();
    let router = adapter.walk.source.current().unwrap();
    install_applied(&router, &[(field, r#"[{"web":["docs"]}]"#)]);
    assert_search_chain(&adapter, failure).await;
}

#[rstest]
#[case::ordinary(r#"[{"web":["docs"]}]"#, r#"[{"web":["wrong"]}]"#, None)]
#[case::window(
    r#"[{"web":["wrong"]}]"#,
    r#"[{"web":["docs"]}]"#,
    Some(category_failure("context_window_fallbacks"))
)]
#[tokio::test]
async fn search_uses_startup_chains(
    #[case] ordinary: &str,
    #[case] window: &str,
    #[case] failure: Option<ErrorClass>,
) {
    let mut adapter = search_adapter();
    adapter.settings = startup_chains(ordinary, window);
    assert_search_chain(&adapter, failure).await;
}

async fn assert_search_chain(adapter: &SearchAdapter, failure: Option<ErrorClass>) {
    let request = GenericRequest {
        call_type: String::from("asearch"),
        logging: None,
        caller: None,
        args: serde_json::from_str(r#"{"model":"web","num_retries":0}"#).unwrap(),
    };
    let tool = Arc::new(RetryTool(Mutex::new(Vec::new()), failure));
    let executor = Arc::clone(&tool);
    adapter.search(request, executor).await.unwrap();
    let attempts = tool.0.lock().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_search_attempt(&attempts[0], "primary");
    assert_search_attempt(&attempts[1], "secondary");
}

#[test]
fn tool_counts_follow_the_matching_list() {
    let list = Arc::new(SearchToolList::new(vec![
        SearchToolEntry {
            search_tool_id: None,
            search_tool_name: Some(String::from("web")),
            search_tool_info: None,
            litellm_params: SearchToolParams {
                search_provider: Some(String::from("primary")),
                api_base: None,
                api_key: None,
                extra: RequestMap::new(),
            },
        },
        SearchToolEntry {
            search_tool_id: None,
            search_tool_name: Some(String::from("web")),
            search_tool_info: None,
            litellm_params: SearchToolParams {
                search_provider: Some(String::from("backup")),
                api_base: None,
                api_key: None,
                extra: RequestMap::new(),
            },
        },
    ]));
    let executor: Executor = Arc::new(Fake);
    let source = SearchSource {
        list,
        search: Arc::new(ToolCall(executor, AttemptScope::default())),
    };
    assert_eq!(source.model_group_size("web"), 2);
    assert_eq!(source.model_group_size("docs"), 0);
}

#[tokio::test]
async fn search_reports_missing_tool() {
    let adapter = search_adapter();
    let router = adapter.walk.source.current().unwrap();
    install_applied(&router, &[("fallbacks", r#"[{"unknown":["docs"]}]"#)]);
    let request = GenericRequest {
        call_type: String::from("asearch"),
        logging: None,
        caller: None,
        args: serde_json::from_str(r#"{"model":"unknown","num_retries":0,"fallbacks":[]}"#)
            .unwrap(),
    };
    let tool = Arc::new(RetryTool::default());
    let executor = Arc::clone(&tool);
    let Err(GenericError::Failed(error)) = adapter.search(request, executor).await else {
        panic!("missing tool should fail without a fallback")
    };
    let FailureCause::Class(ErrorClass::Unclassified(context)) = error.cause else {
        panic!("expected a search tool selection error")
    };
    assert!(context.message.contains("Search tool 'unknown' not found"));
    assert!(tool.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mock_rate_limit_error_fails_before_the_tool_call() {
    let request = GenericRequest {
        call_type: String::from("asearch"),
        logging: None,
        caller: None,
        args: serde_json::from_str(
            r#"{"model":"web","num_retries":0,"mock_testing_rate_limit_error":true}"#,
        )
        .unwrap(),
    };
    let tool = Arc::new(RetryTool::default());
    let executor = Arc::clone(&tool);
    let outcome = search_adapter().search(request, executor).await;
    let Err(error) = outcome else {
        panic!("mock rate limit did not stop the search")
    };
    let GenericError::Failed(failure) = error else {
        panic!("mock rate limit must fail as a provider error")
    };
    let FailureCause::Class(ErrorClass::RateLimit(_)) = failure.cause else {
        panic!("mock rate limit must be a RateLimit error")
    };
    assert!(tool.0.lock().unwrap().is_empty());
}

#![cfg(test)]

use super::super::search::ToolCall;
use super::super::search_walk::SearchSource;
use super::{Fake, search_adapter};
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::search_tool_routing::entry::{
    SearchToolEntry, SearchToolList, SearchToolParams,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_types::ports::{Executor, Search as _};
use std::sync::Arc;

#[test]
fn tool_counts_follow_the_matching_list() {
    let list = Arc::new(SearchToolList::new(vec![SearchToolEntry {
        search_tool_id: None,
        search_tool_name: Some(String::from("web")),
        search_tool_info: None,
        litellm_params: SearchToolParams {
            search_provider: Some(String::from("primary")),
            api_base: None,
            api_key: None,
            extra: RequestMap::new(),
        },
    }]));
    let executor: Executor = Arc::new(Fake);
    let source = SearchSource {
        list,
        search: Arc::new(ToolCall(executor)),
    };
    assert_eq!(source.model_group_size("web"), 1);
    assert_eq!(source.model_group_size("docs"), 0);
}

#[tokio::test]
async fn mock_rate_limit_error_fails_before_the_tool_call() {
    let request = GenericRequest {
        call_type: String::from("asearch"),
        args: serde_json::from_str(
            r#"{"model":"web","num_retries":0,"mock_testing_rate_limit_error":true}"#,
        )
        .unwrap(),
    };
    let executor: Executor = Arc::new(Fake);
    let outcome = search_adapter().search(request, executor).await;
    let Err(error) = outcome else {
        panic!("mock rate limit did not stop the search")
    };
    assert!(error.to_string().contains("rate limit"));
}

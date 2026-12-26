#![cfg(test)]

use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_router::search_tool_routing::attempt::SearchAttempt;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;

use super::arguments;

const OPTIONS: &str = r#"{
        "query": "q",
        "country": "US",
        "timeout": 1.25,
        "max_tokens_per_page": 0,
        "max_results": null,
        "search_domain_filter": [],
        "extra_headers": {"x-test": "sent"},
        "topic": "science",
        "original_function": "asearch",
        "original_generic_function": "asearch",
        "specific_deployment": true,
        "include_fallback_errors": true,
        "__b8630_retry_skipped": [],
        "user_config": {},
        "router_settings_override": {},
        "model_group_retry_policy": {"docs": {"RateLimitErrorRetries": 1}},
        "context_window_fallbacks": [],
        "content_policy_fallbacks": []
    }"#;

#[test]
fn separates_search_options() {
    let mut attempt = SearchAttempt {
        search_provider: "tavily".to_owned(),
        api_key: None,
        api_base: None,
        params: serde_json::from_str(OPTIONS).unwrap(),
    };
    attempt
        .params
        .insert(ATTEMPTED_TARGETS.to_owned(), Json::List(Vec::new()));
    let request = arguments(attempt).unwrap();
    assert_eq!(request.query, Json::Text("q".to_owned()));
    assert_eq!(request.timeout, Some(Duration::from_millis(1250)));
    assert_eq!(request.options.max_tokens_per_page, Some(0));
    assert_eq!(request.options.max_results, None);
    assert_eq!(request.options.search_domain_filter, Some(Vec::new()));
    assert_eq!(request.options.country.as_deref(), Some("US"));
    assert_eq!(
        request.extra_headers.get("x-test").map(String::as_str),
        Some("sent")
    );
    assert!(!request.kwargs.contains_key("model_group_retry_policy"));
    assert_eq!(request.kwargs.len(), 1);
    assert_eq!(
        request.kwargs.get("topic"),
        Some(&Json::Text("science".to_owned()))
    );
}

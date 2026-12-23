use super::*;

#[test]
fn secrets_entry_debug_redacts_the_api_key() {
    let mut tool = entry("web", "perplexity", &[]);
    tool.litellm_params.api_key = Some(SecretString::from(API_KEY));
    let list = SearchToolList::new(vec![tool]);
    let printed = format!("{list:?}");
    assert!(!printed.contains(API_KEY));
    assert!(printed.contains("REDACTED"));
    let search = FakeSearch::answering(Vec::new());
    let aliases = AliasMap::new();
    let printed_route = format!("{:?}", route(&list, &search, &aliases));
    assert!(!printed_route.contains(API_KEY));
    assert!(printed_route.contains("REDACTED"));
}

#[test]
fn secrets_attempt_debug_redacts_the_api_key() {
    let mut tool = entry("web", "perplexity", &[]);
    tool.litellm_params.api_key = Some(SecretString::from(API_KEY));
    let list = SearchToolList::new(vec![tool]);
    let attempt = select_attempt(&list, "web", &JsonMap::new(), &mut Fixed { value: 0 }).unwrap();
    let printed = format!("{attempt:?}");
    assert!(!printed.contains(API_KEY));
    assert!(printed.contains("REDACTED"));
}

#[test]
fn secrets_logs_never_contain_the_api_key() {
    let (logs, _guard) = capture_logs();
    let mut tool = entry("web", "perplexity", &[("timeout", json("3"))]);
    tool.litellm_params.api_key = Some(SecretString::from(API_KEY));
    let list = SearchToolList::new(vec![tool]);
    let call_params = fields(&[("api_key", Json::Text(String::from(API_KEY)))]);
    let picked = select_attempt(&list, "web", &call_params, &mut Fixed { value: 0 }).unwrap();
    assert_eq!(picked.search_provider, "perplexity");
    let mut nameless = entry("web", "perplexity", &[]);
    nameless.litellm_params.api_key = Some(SecretString::from(API_KEY));
    nameless.litellm_params.search_provider = None;
    list.replace(vec![nameless]);
    let error = select_attempt(&list, "web", &call_params, &mut Fixed { value: 0 }).unwrap_err();
    assert_eq!(
        error.to_string(),
        "search_provider not found in litellm_params for search tool 'web'"
    );
    assert!(!logs.messages().contains(API_KEY));
}

#[tokio::test(start_paused = true)]
async fn secrets_route_log_never_contains_the_caller_api_key() {
    let (logs, _guard) = capture_logs();
    let harness = Harness::new(0);
    let list = SearchToolList::new(vec![entry("web", "perplexity", &[])]);
    let search = FakeSearch::answering(vec![Ok(answer())]);
    let aliases = AliasMap::new();
    let call_params = fields(&[
        ("search_tool_name", Json::Text(String::from("web"))),
        ("api_key", Json::Text(String::from(API_KEY))),
    ]);
    let response = harness
        .run(
            route(&list, &search, &aliases),
            call_params,
            &mut NoFallbacks,
            &mut Fixed { value: 0 },
        )
        .await;
    assert!(matches!(response, Ok(Response::Object(_))));
    let messages = logs.messages();
    let line = messages
        .split('|')
        .find(|line| line.contains("Inside SearchAPIRouter.async_search_with_fallbacks()"))
        .unwrap();
    assert!(!line.contains(API_KEY));
}

#[rstest]
#[case::route_map_wins(Some("route=1"), Some("request=2"), "route=1")]
#[case::empty_route_falls_through(Some(""), Some("request=2"), "request=2")]
#[case::request_used_without_route(None, Some("request=2"), "request=2")]
#[case::both_empty(Some(""), Some(""), "")]
#[tokio::test]
async fn query_the_requested_query_falls_through(
    #[case] route: Option<&str>,
    #[case] request_query: Option<&str>,
    #[case] expected: &str,
) {
    let harness = Harness::new();
    let mut args = support::args();
    args.query_params = route.map(support::pairs);
    let mut req = support::request(r#"{"model":"m"}"#);
    req.query_params = support::pairs(request_query.unwrap_or_default());
    let prepared = harness.ok(&args, &req);
    let expected_query = if expected.is_empty() {
        None
    } else {
        Some(support::requested(expected))
    };
    assert_eq!(prepared.requested_query, expected_query);
    let expected_logging = if expected.is_empty() {
        args.target.clone()
    } else {
        format!("{}?{expected}", args.target)
    };
    assert_eq!(prepared.logging_url, expected_logging);
}

#[tokio::test]
async fn query_the_merge_replaces_the_url_query_and_clears_the_requested_query() {
    let harness = Harness::new();
    let mut args = support::args();
    args.target = "https://upstream.example/v1/chat?keep=1&keep=2".to_owned();
    args.default_query_params = Some(support::requested("api-version=2024"));
    args.query_params = Some(support::pairs("page=2"));
    let prepared = harness.ok(&args, &support::request(r#"{"model":"m"}"#));
    assert_eq!(
        prepared.url.as_str(),
        "https://upstream.example/v1/chat?api-version=2024&keep=1&keep=2&page=2"
    );
    assert_eq!(prepared.requested_query, None);
    assert_eq!(prepared.logging_url, prepared.url.as_str());
}

#[tokio::test]
async fn query_the_merge_runs_for_the_flag_alone() {
    let harness = Harness::new();
    let mut args = support::args();
    args.merge_query_params = Some(true);
    let mut req = support::request(r#"{"model":"m"}"#);
    req.query_params = support::pairs("page=2");
    let prepared = harness.ok(&args, &req);
    assert_eq!(
        prepared.url.as_str(),
        "https://api.anthropic.com/v1/messages?page=2"
    );
    assert_eq!(prepared.requested_query, None);
    assert_eq!(prepared.logging_url, prepared.url.as_str());
}

#[tokio::test]
async fn query_the_merge_with_nothing_to_merge_leaves_no_question_mark() {
    let harness = Harness::new();
    let mut args = support::args();
    args.merge_query_params = Some(true);
    let prepared = harness.ok(&args, &support::request("{}"));
    assert_eq!(prepared.url.as_str(), args.target);
    assert_eq!(prepared.requested_query, None);
    assert_eq!(prepared.logging_url, args.target);
}

#[rstest]
#[case::no_defaults(None, false)]
#[case::empty_defaults(Some(""), false)]
#[case::defaults_alone(Some("d=1"), true)]
#[tokio::test]
async fn query_the_merge_is_skipped_without_defaults_or_the_flag(
    #[case] defaults: Option<&str>,
    #[case] merged: bool,
) {
    let harness = Harness::new();
    let mut args = support::args();
    args.default_query_params = defaults.map(support::requested);
    let mut req = support::request(r#"{"model":"m"}"#);
    req.query_params = support::pairs("page=2");
    let prepared = harness.ok(&args, &req);
    if merged {
        assert_eq!(
            prepared.url.as_str(),
            "https://api.anthropic.com/v1/messages?d=1&page=2"
        );
        assert_eq!(prepared.requested_query, None);
    } else {
        assert_eq!(prepared.url.as_str(), args.target);
        assert_eq!(prepared.requested_query, Some(support::requested("page=2")));
        assert_eq!(prepared.logging_url, format!("{}?page=2", args.target));
    }
}

#[rstest]
#[case::after_question_mark(
    "https://upstream.example/v1/chat?existing=1",
    "a=x y",
    "https://upstream.example/v1/chat?existing=1&a=x y"
)]
#[case::question_mark_added(
    "https://upstream.example/v1/chat",
    "a=x y",
    "https://upstream.example/v1/chat?a=x y"
)]
#[case::nothing_to_append(
    "https://upstream.example/v1/chat",
    "",
    "https://upstream.example/v1/chat"
)]
#[tokio::test]
async fn query_the_logging_url_joins_raw_pairs_with_the_right_separator(
    #[case] target: &str,
    #[case] request_query: &str,
    #[case] expected: &str,
) {
    let harness = Harness::new();
    let mut args = support::args();
    args.target = target.to_owned();
    let mut req = support::request(r#"{"model":"m"}"#);
    req.query_params = support::pairs(request_query);
    let prepared = harness.ok(&args, &req);
    assert_eq!(prepared.url.as_str(), target);
    assert_eq!(prepared.logging_url, expected);
}

#[test]
fn query_an_empty_requested_query_adds_no_separator() {
    let url = Url::parse("https://upstream.example/v1/chat?existing=1").unwrap();
    let requested = QueryParameters::new();
    assert_eq!(
        super::query::logging_url(&url, Some(&requested)),
        "https://upstream.example/v1/chat?existing=1"
    );
}

#[tokio::test]
async fn query_repeated_default_values_stay_repeated_pairs_after_the_merge() {
    let harness = Harness::new();
    let mut args = support::args();
    let mut defaults = support::requested("");
    defaults.insert(
        "a".to_owned(),
        QueryValue::Multiple(vec!["1".to_owned(), "2".to_owned()]),
    );
    args.default_query_params = Some(defaults);
    let prepared = harness.ok(&args, &support::request("{}"));
    assert_eq!(
        prepared.url.as_str(),
        "https://api.anthropic.com/v1/messages?a=1&a=2"
    );
}

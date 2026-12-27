#[rstest]
#[case::body_true_beats_route(r#"{"stream":true}"#, Some(false), Some(true))]
#[case::body_false_beats_route(r#"{"stream":false}"#, Some(true), Some(false))]
#[case::null_beats_the_route(r#"{"stream":null}"#, Some(true), Some(false))]
#[case::null_without_route(r#"{"stream":null}"#, None, Some(false))]
#[case::missing_key_uses_the_route(r#"{"model":"m"}"#, Some(true), Some(true))]
#[case::missing_key_without_route("{}", None, None)]
#[tokio::test]
async fn stream_the_body_flag_beats_the_route(
    #[case] body: &str,
    #[case] route: Option<bool>,
    #[case] expected: Option<bool>,
) {
    let mut args = support::args();
    args.stream = route;
    let prepared = Harness::new().ok(&args, &support::request(body));
    assert_eq!(prepared.stream, expected);
}

#[tokio::test]
async fn stream_a_non_boolean_flag_is_a_body_error_after_kwargs() {
    let failure =
        Harness::new().failure(&support::args(), &support::request(r#"{"stream":"yes"}"#));
    assert!(matches!(
        &failure.error,
        PassThroughError::Body {
            source: BodyFailure::StreamNotBoolean
        }
    ));
    assert!(failure.context.kwargs.is_some());
    assert!(failure.context.body.is_some());
    assert!(failure.context.logging_obj.is_some());
}

#[tokio::test]
async fn stream_the_hooked_body_decides_the_flag() {
    let harness = Harness::new();
    harness
        .hooks
        .set_replacement(support::json_map(r#"{"stream":true}"#));
    let mut args = support::args();
    args.stream = Some(false);
    let prepared = harness.ok(&args, &support::request(r#"{"stream":false}"#));
    assert_eq!(prepared.stream, Some(true));
}

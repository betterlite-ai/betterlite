#[tokio::test]
async fn error_a_bad_target_is_a_url_error_with_only_the_call_id() {
    let mut args = support::args();
    args.target = "not a url".to_owned();
    let harness = Harness::new();
    let failure = harness.failure(&args, &support::request("{}"));
    assert!(matches!(&failure.error, PassThroughError::Url { .. }));
    Uuid::parse_str(&failure.context.call_id).unwrap();
    assert!(failure.context.url.is_none());
    assert!(failure.context.body.is_none());
    assert!(failure.context.kwargs.is_none());
    assert!(failure.context.logging_obj.is_none());
    assert!(format!("{failure:?}").contains(&failure.context.call_id));
    assert!(harness.events().is_empty());
}

#[tokio::test]
async fn error_a_hook_failure_is_passed_on_unchanged() {
    let harness = Harness::new();
    harness.hooks.fail_pre_call();
    let args = support::args();
    let failure = harness.failure(&args, &support::request(r#"{"model":"m"}"#));
    match &failure.error {
        PassThroughError::HookRaised { source } => {
            assert_eq!(source.to_string(), support::HOOK_MESSAGE);
        }
        other @ (PassThroughError::Url { .. }
        | PassThroughError::Hook { .. }
        | PassThroughError::Body { .. }
        | PassThroughError::Upstream { .. }
        | PassThroughError::Logging { .. }) => panic!("unexpected error: {other}"),
    }
    assert!(failure.context.logging_obj.is_some());
    assert_eq!(
        failure.context.url.as_ref().map(Url::as_str),
        Some(args.target.as_str())
    );
    assert_eq!(
        failure.context.body,
        Some(support::json_map(r#"{"model":"m"}"#))
    );
    assert!(failure.context.kwargs.is_none());
    assert_eq!(
        harness.events(),
        vec!["logging".to_owned(), "hook".to_owned()]
    );
}

#[tokio::test]
async fn error_a_logging_failure_has_no_logging_object() {
    let harness = Harness::new();
    harness.factory.fail();
    let failure = harness.failure(&support::args(), &support::request(r#"{"model":"m"}"#));
    assert!(matches!(
        &failure.error,
        PassThroughError::Logging {
            source: LoggingFailure::State { .. }
        }
    ));
    assert!(failure.context.logging_obj.is_none());
    assert_eq!(
        failure.context.body,
        Some(support::json_map(r#"{"model":"m"}"#))
    );
    assert!(failure.context.kwargs.is_none());
    assert_eq!(harness.events(), vec!["logging".to_owned()]);
}

#[tokio::test]
async fn error_a_pool_failure_keeps_the_logging_object_and_leaves_kwargs_unset() {
    let harness = Harness::new();
    harness.pool.fail();
    let failure = harness.failure(&support::args(), &support::request(r#"{"model":"m"}"#));
    assert!(matches!(
        &failure.error,
        PassThroughError::Upstream {
            source: UpstreamFailure::Pool { .. }
        }
    ));
    assert!(failure.context.logging_obj.is_some());
    assert_eq!(
        failure.context.body,
        Some(support::json_map(r#"{"model":"m"}"#))
    );
    assert!(failure.context.kwargs.is_none());
    assert_eq!(
        harness.events(),
        vec!["logging".to_owned(), "hook".to_owned(), "pool".to_owned()]
    );
}

#[tokio::test]
async fn error_a_negative_timeout_is_a_timeout_error_and_the_pool_is_not_asked() {
    let harness = Harness::new();
    let mut args = support::args();
    args.timeout = Some(-1.0_f64);
    let failure = harness.failure(&args, &support::request(r#"{"model":"m"}"#));
    match &failure.error {
        PassThroughError::Upstream {
            source: UpstreamFailure::Timeout { seconds, .. },
        } => assert!(*seconds < 0.0_f64),
        other @ (PassThroughError::Url { .. }
        | PassThroughError::Hook { .. }
        | PassThroughError::HookRaised { .. }
        | PassThroughError::Body { .. }
        | PassThroughError::Upstream { .. }
        | PassThroughError::Logging { .. }) => panic!("unexpected error: {other}"),
    }
    assert!(failure.context.logging_obj.is_some());
    assert!(harness.pool.timeouts().is_empty());
    assert_eq!(
        harness.events(),
        vec!["logging".to_owned(), "hook".to_owned()]
    );
}

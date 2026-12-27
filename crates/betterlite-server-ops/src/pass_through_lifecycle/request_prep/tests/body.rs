#[tokio::test]
async fn body_a_non_empty_custom_body_wins() {
    let harness = Harness::new();
    let mut args = support::args();
    args.custom_body = Some(support::json_map(r#"{"custom":true}"#));
    let prepared = harness.ok(&args, &support::request(r#"{"model":"request"}"#));
    assert_eq!(prepared.body, support::json_map(r#"{"custom":true}"#));
    assert_eq!(harness.spec().model, "unknown");
    assert_eq!(harness.view().body, support::json_map(r#"{"custom":true}"#));
}

#[tokio::test]
async fn body_an_empty_custom_body_is_ignored() {
    let harness = Harness::new();
    let mut args = support::args();
    args.custom_body = Some(support::json_map("{}"));
    let prepared = harness.ok(&args, &support::request(r#"{"model":"m"}"#));
    assert_eq!(prepared.body, support::json_map(r#"{"model":"m"}"#));
    assert_eq!(harness.spec().model, "m");
}

#[tokio::test]
async fn body_a_multipart_request_is_not_read() {
    let harness = Harness::new();
    let mut req = support::request("{not json");
    req.headers = support::headers(&[("content-type", "multipart/form-data; boundary=caller")]);
    let prepared = harness.ok(&support::args(), &req);
    assert!(prepared.is_multipart);
    assert_eq!(prepared.body, support::json_map("{}"));
    assert_eq!(harness.spec().model, "unknown");
}

#[tokio::test]
async fn body_an_empty_custom_body_still_counts_as_missing_for_multipart() {
    let harness = Harness::new();
    let mut args = support::args();
    args.custom_body = Some(support::json_map("{}"));
    let mut req = support::request("{not json");
    req.headers = support::headers(&[("content-type", "multipart/form-data; boundary=caller")]);
    let prepared = harness.ok(&args, &req);
    assert!(prepared.is_multipart);
    assert_eq!(prepared.body, support::json_map("{}"));
    assert_eq!(harness.spec().model, "unknown");
}

#[tokio::test]
async fn body_a_multipart_request_with_a_custom_body_stays_json() {
    let harness = Harness::new();
    let mut args = support::args();
    args.custom_body = Some(support::json_map(r#"{"custom":true}"#));
    let mut req = support::request("{not json");
    req.headers = support::headers(&[("content-type", "multipart/form-data; boundary=caller")]);
    let prepared = harness.ok(&args, &req);
    assert!(!prepared.is_multipart);
    assert_eq!(prepared.body, support::json_map(r#"{"custom":true}"#));
}

#[tokio::test]
async fn body_a_json_request_is_read_into_the_body() {
    let harness = Harness::new();
    let prepared = harness.ok(
        &support::args(),
        &support::request(r#"{"model":"m","temperature":0}"#),
    );
    assert_eq!(
        prepared.body,
        support::json_map(r#"{"model":"m","temperature":0}"#)
    );
    assert!(!prepared.is_multipart);
}

#[tokio::test]
async fn body_invalid_json_is_a_body_error() {
    let harness = Harness::new();
    let failure = harness.failure(&support::args(), &support::request("{oops"));
    assert!(matches!(
        &failure.error,
        PassThroughError::Body {
            source: BodyFailure::Decode { .. }
        }
    ));
    assert!(failure.context.body.is_none());
    assert!(failure.context.logging_obj.is_none());
    assert!(harness.events().is_empty());
}

#[tokio::test]
async fn body_a_non_object_json_is_a_body_error() {
    let harness = Harness::new();
    let failure = harness.failure(&support::args(), &support::request("[1,2]"));
    assert!(matches!(
        &failure.error,
        PassThroughError::Body {
            source: BodyFailure::Decode { .. }
        }
    ));
    assert!(failure.context.body.is_none());
}

#[tokio::test]
async fn body_unreadable_bytes_give_an_empty_map() {
    let harness = Harness::new();
    let mut req = support::request("");
    req.body.bytes = Bytes::from_static(b"\xff\xfe");
    let prepared = harness.ok(&support::args(), &req);
    assert_eq!(prepared.body, support::json_map("{}"));
    assert_eq!(harness.spec().model, "unknown");
}

#[rstest]
#[case::missing("{}", "unknown")]
#[case::empty(r#"{"model":""}"#, "unknown")]
#[case::not_a_string(r#"{"model":5}"#, "unknown")]
#[case::present(r#"{"model":"m"}"#, "m")]
#[tokio::test]
async fn body_the_model_is_unknown_when_missing_or_empty(
    #[case] source: &str,
    #[case] expected: &str,
) {
    let harness = Harness::new();
    let prepared = harness.ok(&support::args(), &support::request(source));
    assert_eq!(harness.spec().model, expected);
    assert_eq!(support::state(&prepared.logging_obj).model, expected);
}

#[tokio::test]
async fn body_guardrails_create_the_metadata_object() {
    let harness = Harness::new();
    let mut args = support::args();
    args.guardrails_config = Some(support::json(r#"{"g":{"request_fields":["prompt"]}}"#));
    let prepared = harness.ok(&args, &support::request(r#"{"model":"m"}"#));
    // litellm keys, metadata among them, are stripped before the body goes upstream
    assert_eq!(prepared.body, support::json_map(r#"{"model":"m"}"#));
    assert_eq!(prepared.guardrails_to_run, vec!["g".to_owned()]);
    assert_eq!(
        harness.view().body,
        support::json_map(r#"{"model":"m","metadata":{"guardrails":{"g":true}}}"#)
    );
}

#[tokio::test]
async fn body_a_non_object_metadata_is_a_body_error() {
    let harness = Harness::new();
    let mut args = support::args();
    args.guardrails_config = Some(support::json(r#"{"g":{"request_fields":["prompt"]}}"#));
    let failure = harness.failure(&args, &support::request(r#"{"model":"m","metadata":5}"#));
    assert!(matches!(
        &failure.error,
        PassThroughError::Body {
            source: BodyFailure::MetadataNotObject
        }
    ));
    assert_eq!(
        failure.context.body,
        Some(support::json_map(r#"{"model":"m","metadata":5}"#))
    );
    assert!(failure.context.logging_obj.is_none());
    assert!(harness.events().is_empty());
}

#[tokio::test]
async fn body_client_litellm_keys_are_stripped_after_the_hook_and_before_logging() {
    let harness = Harness::new();
    let mut args = support::args();
    let custom = support::json_map(
        r#"{"model":"m","litellm_call_id":"client","litellm_logging_obj":"client"}"#,
    );
    args.custom_body = Some(custom.clone());
    let prepared = harness.ok(&args, &support::request("{}"));
    assert_eq!(prepared.body, support::json_map(r#"{"model":"m"}"#));
    assert_eq!(harness.view().body, custom);
    let proxy = prepared
        .kwargs
        .litellm_params
        .get("proxy_server_request")
        .unwrap();
    assert_eq!(
        object(proxy).get("body"),
        Some(&support::json(r#"{"model":"m"}"#))
    );
    let details = support::details(&prepared.logging_obj);
    let additional = object(details.get("additional_args").unwrap());
    assert_eq!(
        additional.get("complete_input_dict"),
        Some(&support::json(r#"{"model":"m"}"#))
    );
}

#[tokio::test]
async fn normalize_none_response_holds_the_decoded_response_text() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    fixture.upstream.body = ExchangeBody::Bytes(Bytes::from_static(b"hello"));
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer.clone());

    completion.complete(fixture.input()).await.unwrap();

    assert_eq!(normalizer.records().len(), 1);
    let records = dispatch.records();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].result,
        SuccessResult::Other(json_of(r#"{"response":"hello"}"#))
    );
}

#[tokio::test]
async fn normalize_unread_body_gives_empty_text() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    fixture.upstream.body = ExchangeBody::NotRead;
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    assert_eq!(
        dispatch.records()[0].result,
        SuccessResult::Other(json_of(r#"{"response":""}"#))
    );
}

#[tokio::test]
async fn normalize_handler_response_object_is_dispatched_as_is() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    let response = PassThroughResponse::ModelResponse(json_of(r#"{"id":"chatcmpl-1"}"#));
    let normalizer = FakeNormalizer::returning(Some(response), PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    assert_eq!(
        dispatch.records()[0].result,
        SuccessResult::Other(json_of(r#"{"id":"chatcmpl-1"}"#))
    );
}

#[tokio::test]
async fn normalize_error_is_returned_to_the_caller() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    let normalizer = FakeNormalizer::failing(ProviderLogError::NotBuilt {
        branch: "anthropic",
    });
    let (completion, ..) = quiet_completion(normalizer);

    match completion.complete(fixture.input()).await {
        Err(SuccessCompletionError::Normalize(ProviderLogError::NotBuilt { branch })) => {
            assert_eq!(branch, "anthropic");
        }
        Ok(()) => panic!("a failing normalize must fail the completion"),
        Err(other) => panic!("unexpected error: {other}"),
    }
    assert!(dispatch.records().is_empty());
}

#[tokio::test]
async fn normalize_invalid_status_is_an_error_before_normalize() {
    let mut fixture = Fixture::new(
        RecordedDispatch::new(),
        "https://api.example.test/v1/widgets",
    );
    fixture.upstream.status_code = 1000;
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer.clone());

    match completion.complete(fixture.input()).await {
        Err(SuccessCompletionError::Status { status }) => assert_eq!(status, 1000),
        Ok(()) => panic!("an invalid status must fail the completion"),
        Err(other) => panic!("unexpected error: {other}"),
    }
    assert!(normalizer.records().is_empty());
}

#[tokio::test]
async fn cost_per_request_is_applied_after_normalize() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    fixture.state.payload.cost_per_request = Some(Decimal::from_str("0.05").unwrap());
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer.clone());

    completion.complete(fixture.input()).await.unwrap();

    let normalized = normalizer.records();
    assert!(
        normalized[0]
            .kwargs
            .entries
            .get(RESPONSE_COST_KEY)
            .is_none()
    );
    assert_eq!(
        dispatch.records()[0].kwargs.entries.get(RESPONSE_COST_KEY),
        Some(&json_of("0.05"))
    );
    assert_eq!(fixture.details(RESPONSE_COST_KEY), Some(json_of("0.05")));
    assert_eq!(fixture.state.call.response_cost, Some(0.05));
}

#[tokio::test]
async fn cost_per_request_zero_is_applied() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    fixture.state.payload.cost_per_request = Some(Decimal::ZERO);
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    assert_eq!(
        dispatch.records()[0].kwargs.entries.get(RESPONSE_COST_KEY),
        Some(&json_of("0.0"))
    );
    assert_eq!(fixture.details(RESPONSE_COST_KEY), Some(json_of("0.0")));
}

#[tokio::test]
async fn cost_upstream_reported_usage_wins() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    fixture.state.call = PassThroughCallState {
        upstream_reported_usage: Some(UpstreamReportedUsage {
            response_cost: Some(0.02),
            total_tokens: Some(7),
        }),
        response_cost: Some(0.02),
        combined_usage_total_tokens: Some(7),
    };
    fixture.state.payload.cost_per_request = Some(Decimal::from_str("0.05").unwrap());
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    assert!(
        dispatch.records()[0]
            .kwargs
            .entries
            .get(RESPONSE_COST_KEY)
            .is_none()
    );
    assert_eq!(fixture.details(RESPONSE_COST_KEY), Some(json_of("0.02")));
    assert_eq!(
        fixture.details(UPSTREAM_REPORTED_USAGE_KEY),
        Some(json_of(r#"{"response_cost":0.02,"total_tokens":7}"#))
    );
    assert_eq!(
        fixture.details(COMBINED_USAGE_KEY),
        Some(json_of(
            r#"{"prompt_tokens":0,"completion_tokens":0,"total_tokens":7,"completion_tokens_details":null,"prompt_tokens_details":null}"#
        ))
    );
}

#[tokio::test]
async fn cost_keeps_a_handler_cost_when_the_payload_has_none() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    let normalizer =
        FakeNormalizer::returning(None, kwargs_of(&[("response_cost", json_of("0.01"))]));
    let (completion, ..) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    assert_eq!(
        dispatch.records()[0].kwargs.entries.get(RESPONSE_COST_KEY),
        Some(&json_of("0.01"))
    );
    assert!(fixture.details(RESPONSE_COST_KEY).is_none());
}

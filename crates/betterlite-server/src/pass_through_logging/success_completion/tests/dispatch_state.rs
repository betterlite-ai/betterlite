#[tokio::test]
async fn dispatch_carries_the_response_times_cache_hit_and_kwargs() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    fixture.cache_hit = true;
    let normalizer = FakeNormalizer::returning(
        Some(PassThroughResponse::ModelResponse(json_of(
            r#"{"id":"m-1"}"#,
        ))),
        kwargs_of(&[("handler_key", Json::Bool(true))]),
    );
    let (completion, ..) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    let records = dispatch.records();
    assert_eq!(records.len(), 1);
    let call = &records[0];
    assert_eq!(
        call.result,
        SuccessResult::Other(json_of(r#"{"id":"m-1"}"#))
    );
    assert_eq!(call.start_time, start_time());
    assert_eq!(call.end_time, end_time());
    assert!(call.cache_hit);
    assert_eq!(
        call.kwargs.entries.get("handler_key"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        call.kwargs.entries.get(STANDARD_PAYLOAD_KEY),
        Some(&fixture.state.payload.to_json())
    );
}

#[tokio::test]
async fn dispatch_returns_the_logging_state_to_the_slot() {
    let mut fixture = Fixture::new(
        RecordedDispatch::new(),
        "https://api.example.test/v1/widgets",
    );
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    assert!(fixture.logging_obj.read(&mut |_state| ()).is_some());
}

#[tokio::test]
async fn provider_input_gets_the_upstream_request_view() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(Arc::clone(&dispatch), "https://api.example.test/v1/widgets");
    fixture.upstream = exchange(
        "PUT",
        "https://upstream.example.test/v2/thing",
        ExchangeBody::Bytes(Bytes::from_static(b"body")),
        headers(&[("x-upstream", "yes")]),
        headers(&[("content-type", "text/plain; charset=utf-8")]),
    );
    fixture.upstream.status_code = 418;
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer.clone());

    completion.complete(fixture.input()).await.unwrap();

    let records = normalizer.records();
    assert_eq!(records.len(), 1);
    let input = &records[0];
    assert_eq!(input.status_code, 418);
    assert_eq!(input.request_method, "PUT");
    assert_eq!(
        input.request_url,
        Url::parse("https://upstream.example.test/v2/thing").unwrap()
    );
    assert_eq!(input.request_headers.get("x-upstream").unwrap(), "yes");
    assert!(input.request_headers.get("content-type").is_none());
    assert_eq!(
        input.response_headers.get("content-type").unwrap(),
        "text/plain; charset=utf-8"
    );
    assert_eq!(input.body, UpstreamBodyText::Read("body".to_owned()));
}

#[tokio::test]
async fn provider_input_carries_the_call_log_bodies_and_times() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = fixture_with_recorded_parts(&dispatch);
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, ..) = quiet_completion(normalizer.clone());

    completion.complete(fixture.input()).await.unwrap();

    let records = normalizer.records();
    assert_eq!(records.len(), 1);
    assert_recorded_parts(&records[0]);
}

fn fixture_with_recorded_parts(dispatch: &Arc<RecordedDispatch>) -> Fixture {
    let mut fixture = Fixture::new(Arc::clone(dispatch), "https://api.example.test/v1/widgets");
    fixture
        .call_log
        .model_call_details
        .insert("marker".to_owned(), Json::Bool(true));
    fixture.response_body = Some(PassThroughResponseBody::Object(
        serde_json::from_str(r#"{"answer":42}"#).unwrap(),
    ));
    fixture.request_body = serde_json::from_str(r#"{"question":"life"}"#).unwrap();
    fixture.result = "relayed".to_owned();
    fixture.cache_hit = true;
    fixture.custom_llm_provider = Some("acme".to_owned());
    fixture.kwargs = kwargs_of(&[("k", Json::Text("v".to_owned()))]);
    fixture
}

fn assert_recorded_parts(input: &NormalizeRecord) {
    assert_eq!(input.call_log_marker, Some(Json::Bool(true)));
    assert!(input.payload_on_logging_obj);
    assert_eq!(
        serde_json::to_string(&input.response_body).unwrap(),
        r#"{"answer":42}"#
    );
    assert_eq!(
        input.request_body,
        serde_json::from_str(r#"{"question":"life"}"#).unwrap()
    );
    assert_eq!(input.url_route, "https://api.example.test/v1/widgets");
    assert_eq!(input.result, "relayed");
    assert_eq!(input.start_time, start_time());
    assert_eq!(input.end_time, end_time());
    assert!(input.cache_hit);
    assert_eq!(input.custom_llm_provider, Some("acme".to_owned()));
    assert_eq!(
        input.kwargs,
        kwargs_of(&[("k", Json::Text("v".to_owned()))])
    );
}

#[test]
fn state_records_the_payload_and_the_cost() {
    let logging_obj = stream_logging_object(RecordedDispatch::new());
    let state = PassThroughRequestState {
        call: PassThroughCallState {
            upstream_reported_usage: None,
            response_cost: Some(0.02),
            combined_usage_total_tokens: None,
        },
        payload: payload(),
    };

    record_on_logging_object(&state, &logging_obj);

    assert_eq!(
        details_of(&logging_obj, PAYLOAD_KEY),
        Some(state.payload.to_json())
    );
    assert_eq!(
        details_of(&logging_obj, RESPONSE_COST_KEY),
        Some(json_of("0.02"))
    );
}

#[test]
fn state_usage_marker() {
    let reported = UpstreamReportedUsage {
        response_cost: Some(0.02),
        total_tokens: Some(7),
    };
    let logging_obj = stream_logging_object(RecordedDispatch::new());
    let state = PassThroughRequestState {
        call: PassThroughCallState {
            upstream_reported_usage: Some(reported),
            response_cost: Some(0.02),
            combined_usage_total_tokens: Some(7),
        },
        payload: payload(),
    };

    record_on_logging_object(&state, &logging_obj);

    assert_eq!(
        details_of(&logging_obj, UPSTREAM_REPORTED_USAGE_KEY),
        Some(json_of(r#"{"response_cost":0.02,"total_tokens":7}"#))
    );
    assert_eq!(
        details_of(&logging_obj, COMBINED_USAGE_KEY),
        Some(json_of(
            r#"{"prompt_tokens":0,"completion_tokens":0,"total_tokens":7,"completion_tokens_details":null,"prompt_tokens_details":null}"#
        ))
    );
}

#[test]
fn state_without_usage_writes_only_the_payload() {
    let quiet = stream_logging_object(RecordedDispatch::new());
    let empty = PassThroughRequestState {
        call: PassThroughCallState::default(),
        payload: payload(),
    };

    record_on_logging_object(&empty, &quiet);

    assert!(details_of(&quiet, UPSTREAM_REPORTED_USAGE_KEY).is_none());
    assert!(details_of(&quiet, COMBINED_USAGE_KEY).is_none());
    assert!(details_of(&quiet, RESPONSE_COST_KEY).is_none());
    assert_eq!(
        details_of(&quiet, PAYLOAD_KEY),
        Some(empty.payload.to_json())
    );
}

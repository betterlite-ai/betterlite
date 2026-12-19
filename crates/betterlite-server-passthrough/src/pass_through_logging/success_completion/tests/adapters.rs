#[test]
fn adapter_tinyfish_builds_the_async_run() {
    let logging_obj = Arc::new(stream_logging_object(RecordedDispatch::new()));
    let body = json_of(r#"{"run_id":"run-1"}"#);
    let kwargs = kwargs_of(&[("header_auth", Json::Bool(true))]);
    let call = TinyfishRunStart {
        response_body: Some(&body),
        logging_obj: Arc::clone(&logging_obj),
        result: "accepted",
        start_time: start_time(),
        cache_hit: true,
        kwargs: &kwargs,
    };

    let run = async_run(&call);

    assert_eq!(run.response_body, Some(&body));
    assert_eq!(run.result, "accepted");
    assert_eq!(run.start_time, start_time());
    assert_eq!(run.kwargs, kwargs);
    assert!(Arc::ptr_eq(&run.logging_obj, &logging_obj));
    assert!(Arc::ptr_eq(&run.log, &logging_obj.dispatch));
}

#[test]
fn adapter_assemblyai_builds_the_leaf_call() {
    let upstream = exchange(
        "PUT",
        "https://api.assemblyai.com/v2/transcript",
        ExchangeBody::NotRead,
        HeaderMap::new(),
        HeaderMap::new(),
    );
    let body = json_of(r#"{"id":"transcript-1"}"#);
    let kwargs = kwargs_of(&[("header_auth", Json::Bool(true))]);
    let call = AssemblyAiCall {
        exchange: &upstream,
        response_body: body.clone(),
        logging_obj: Arc::new(stream_logging_object(RecordedDispatch::new())),
        url_route: "https://api.assemblyai.com/v2/transcript",
        result: "submitted",
        start_time: start_time(),
        end_time: end_time(),
        cache_hit: true,
        kwargs: &kwargs,
    };

    let leaf_call = assembly_log_call(call);

    assert_eq!(leaf_call.request_method, "PUT");
    assert_eq!(leaf_call.response_body, body);
    assert_eq!(
        leaf_call.url_route.as_deref(),
        Some("https://api.assemblyai.com/v2/transcript")
    );
    assert_eq!(leaf_call.result, "submitted");
    assert_eq!(leaf_call.start_time, start_time());
    assert_eq!(leaf_call.end_time, end_time());
    assert!(leaf_call.cache_hit);
    assert_eq!(leaf_call.kwargs, kwargs);
}

#[test]
fn adapter_transcribe_builds_the_schedule_input() {
    let upstream = exchange(
        "POST",
        "https://transcribe.us-east-1.amazonaws.com/",
        ExchangeBody::NotRead,
        headers(&[("x-amz-target", "AWSTranscribe.StartTranscriptionJob")]),
        HeaderMap::new(),
    );
    let response_body: JsonMap =
        serde_json::from_str(r#"{"TranscriptionJob":{"JobName":"job-1"}}"#).unwrap();
    let request_body: JsonMap =
        serde_json::from_str(r#"{"TranscriptionJobName":"job-1"}"#).unwrap();
    let log_payload = payload();
    let mut kwargs = kwargs_of(&[("header_auth", Json::Bool(true))]);
    kwargs
        .entries
        .insert(STANDARD_PAYLOAD_KEY.to_owned(), log_payload.to_json());
    let logging_obj = Arc::new(stream_logging_object(RecordedDispatch::new()));
    let call = TranscribeScheduleCall {
        exchange: &upstream,
        response_body: Some(&response_body),
        logging_obj: Arc::clone(&logging_obj),
        url_route: "https://transcribe.us-east-1.amazonaws.com/",
        result: "submitted",
        start_time: start_time(),
        end_time: end_time(),
        cache_hit: true,
        request_body: &request_body,
        log: Arc::clone(&logging_obj.dispatch),
        kwargs: &kwargs,
    };
    let builder: Arc<dyn StandardPayloadBuilder> = Arc::new(NoopPayloadBuilder);

    let input = transcribe_schedule(call, builder);

    assert_transcribe_request(&input, &response_body, &request_body);
    assert_transcribe_logging(&input, &logging_obj, &log_payload.to_json());
}

fn assert_transcribe_request(
    input: &ScheduleInput<'_>,
    response_body: &JsonMap,
    request_body: &JsonMap,
) {
    assert_eq!(
        input.request_headers.get("x-amz-target").unwrap(),
        "AWSTranscribe.StartTranscriptionJob"
    );
    assert_eq!(
        input.request_url.host_str(),
        Some("transcribe.us-east-1.amazonaws.com")
    );
    assert_eq!(input.response_body, Some(response_body));
    assert_eq!(
        input.url_route,
        "https://transcribe.us-east-1.amazonaws.com/"
    );
    assert_eq!(input.request_body, request_body);
}

fn assert_transcribe_logging(
    input: &ScheduleInput<'_>,
    logging_obj: &Arc<StreamLoggingObject>,
    expected_payload: &Json,
) {
    assert_eq!(input.result, "submitted");
    assert_eq!(input.start_time, start_time());
    assert_eq!(input.end_time, end_time());
    assert!(input.cache_hit);
    assert!(Arc::ptr_eq(&input.log, &logging_obj.dispatch));
    assert!(Arc::ptr_eq(&input.logging_obj, logging_obj));
    assert_eq!(
        input.kwargs.entries.get(STANDARD_PAYLOAD_KEY),
        Some(expected_payload)
    );
    assert_eq!(
        input.kwargs.entries.get("header_auth"),
        Some(&Json::Bool(true))
    );
}

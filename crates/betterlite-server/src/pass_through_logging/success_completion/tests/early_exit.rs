fn object_body(json: &str) -> PassThroughResponseBody {
    PassThroughResponseBody::Object(serde_json::from_str(json).unwrap())
}

#[tokio::test]
async fn tinyfish_skip_returns_before_any_dispatch() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(
        Arc::clone(&dispatch),
        "https://agent.tinyfish.ai/v1/automation/run/run-1",
    );
    fixture.upstream.request_method = Method::GET;
    fixture.custom_llm_provider = Some("tinyfish".to_owned());
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, tinyfish, assemblyai, transcribe) = quiet_completion(Arc::clone(&normalizer));

    completion.complete(fixture.input()).await.unwrap();

    assert!(tinyfish.records().is_empty());
    assert!(assemblyai.records().is_empty());
    assert!(transcribe.records().is_empty());
    assert!(normalizer.records().is_empty());
    assert!(dispatch.records().is_empty());
    assert!(fixture.details(PAYLOAD_KEY).is_some());
}

#[tokio::test]
async fn tinyfish_run_async_passes_the_object_body_and_no_times() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(
        Arc::clone(&dispatch),
        "https://agent.tinyfish.ai/v1/automation/run-async",
    );
    fixture.custom_llm_provider = Some("tinyfish".to_owned());
    fixture.response_body = Some(object_body(r#"{"run_id":"run-1"}"#));
    fixture.kwargs = kwargs_of(&[("header_auth", Json::Bool(true))]);
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, tinyfish, assemblyai, _transcribe) = quiet_completion(Arc::clone(&normalizer));

    completion.complete(fixture.input()).await.unwrap();

    let records = tinyfish.records();
    assert_eq!(records.len(), 1);
    let call = &records[0];
    assert_eq!(call.response_body, Some(json_of(r#"{"run_id":"run-1"}"#)));
    assert_eq!(call.result, "");
    assert_eq!(call.start_time, start_time());
    assert!(!call.cache_hit);
    assert_eq!(call.kwargs, kwargs_of(&[("header_auth", Json::Bool(true))]));
    assert!(Arc::ptr_eq(&call.logging_obj, &fixture.logging_obj));
    assert!(assemblyai.records().is_empty());
    assert!(normalizer.records().is_empty());
    assert!(dispatch.records().is_empty());
    assert!(fixture.details(RESPONSE_COST_KEY).is_none());
}

#[tokio::test]
async fn tinyfish_run_async_with_a_list_body_passes_none() {
    let mut fixture = Fixture::new(
        RecordedDispatch::new(),
        "https://agent.tinyfish.ai/v1/automation/run-async",
    );
    fixture.custom_llm_provider = Some("tinyfish".to_owned());
    fixture.response_body = Some(PassThroughResponseBody::List(Vec::new()));
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, tinyfish, _assemblyai, _transcribe) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    let records = tinyfish.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].response_body, None);
}

#[tokio::test]
async fn tinyfish_run_falls_through_to_normalize() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(
        Arc::clone(&dispatch),
        "https://agent.tinyfish.ai/v1/automation/run",
    );
    fixture.custom_llm_provider = Some("tinyfish".to_owned());
    fixture.response_body = Some(object_body(r#"{"run_id":"run-1"}"#));
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, tinyfish, _assemblyai, _transcribe) =
        quiet_completion(Arc::clone(&normalizer));

    completion.complete(fixture.input()).await.unwrap();

    assert!(tinyfish.records().is_empty());
    assert_eq!(normalizer.records().len(), 1);
    assert_eq!(dispatch.records().len(), 1);
}

#[tokio::test]
async fn assemblyai_post_logs_the_object_body() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(
        Arc::clone(&dispatch),
        "https://api.assemblyai.com/v2/transcript",
    );
    fixture.response_body = Some(object_body(r#"{"id":"transcript-1"}"#));
    fixture.result = "submitted".to_owned();
    fixture.cache_hit = true;
    fixture.kwargs = kwargs_of(&[("header_auth", Json::Bool(true))]);
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, tinyfish, assemblyai, _transcribe) = quiet_completion(Arc::clone(&normalizer));

    completion.complete(fixture.input()).await.unwrap();

    let records = assemblyai.records();
    assert_eq!(records.len(), 1);
    let call = &records[0];
    assert_eq!(call.request_method, "POST");
    assert_eq!(call.response_body, json_of(r#"{"id":"transcript-1"}"#));
    assert_eq!(call.url_route, "https://api.assemblyai.com/v2/transcript");
    assert_eq!(call.result, "submitted");
    assert_eq!(call.start_time, start_time());
    assert_eq!(call.end_time, end_time());
    assert!(call.cache_hit);
    assert_eq!(call.kwargs, kwargs_of(&[("header_auth", Json::Bool(true))]));
    assert!(tinyfish.records().is_empty());
    assert!(normalizer.records().is_empty());
    assert!(dispatch.records().is_empty());
    assert!(fixture.details(RESPONSE_COST_KEY).is_none());
}

#[tokio::test]
async fn assemblyai_non_object_body_becomes_an_empty_object() {
    let mut fixture = Fixture::new(
        RecordedDispatch::new(),
        "https://api.assemblyai.com/v2/transcript",
    );
    fixture.response_body = Some(PassThroughResponseBody::List(Vec::new()));
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, _tinyfish, assemblyai, _transcribe) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    let records = assemblyai.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].response_body, Json::Object(IndexMap::new()));
}

#[tokio::test]
async fn assemblyai_get_never_logs() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(
        Arc::clone(&dispatch),
        "https://api.assemblyai.com/v2/transcript/job-1",
    );
    fixture.upstream.request_method = Method::GET;
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, _tinyfish, assemblyai, _transcribe) = quiet_completion(normalizer);

    completion.complete(fixture.input()).await.unwrap();

    assert!(assemblyai.records().is_empty());
    assert!(dispatch.records().is_empty());
}

#[tokio::test]
async fn assemblyai_azure_speech_is_never_logged() {
    let mut fixture = Fixture::new(
        RecordedDispatch::new(),
        "https://api.assemblyai.com/v2/transcript",
    );
    fixture.custom_llm_provider = Some("azure_speech".to_owned());
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, _tinyfish, assemblyai, _transcribe) =
        quiet_completion(Arc::clone(&normalizer));

    completion.complete(fixture.input()).await.unwrap();

    assert!(assemblyai.records().is_empty());
    assert_eq!(normalizer.records().len(), 1);
}

#[tokio::test]
async fn langfuse_route_returns_with_only_the_payload_recorded() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(
        Arc::clone(&dispatch),
        "https://cloud.langfuse.com/langfuse/api/public/traces",
    );
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, _tinyfish, _assemblyai, _transcribe) =
        quiet_completion(Arc::clone(&normalizer));

    completion.complete(fixture.input()).await.unwrap();

    assert!(normalizer.records().is_empty());
    assert!(dispatch.records().is_empty());
    assert_eq!(
        fixture.details(PAYLOAD_KEY),
        Some(fixture.state.payload.to_json())
    );
}

#[tokio::test]
async fn transcribe_priced_start_schedules_with_the_normal_dispatcher() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(
        Arc::clone(&dispatch),
        "https://transcribe.us-east-1.amazonaws.com/",
    );
    fixture.custom_llm_provider = Some("transcribe".to_owned());
    fixture.upstream.request_headers =
        headers(&[("x-amz-target", "AWSTranscribe.StartTranscriptionJob")]);
    fixture.request_body = serde_json::from_str(r#"{"TranscriptionJobName":"job-1"}"#).unwrap();
    fixture.response_body = Some(object_body(r#"{"TranscriptionJob":{"JobName":"job-1"}}"#));
    fixture.result = "submitted".to_owned();
    fixture.kwargs = kwargs_of(&[("header_auth", Json::Bool(true))]);
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, _tinyfish, _assemblyai, transcribe) =
        quiet_completion(Arc::clone(&normalizer));

    completion.complete(fixture.input()).await.unwrap();

    let records = transcribe.records();
    assert_eq!(records.len(), 1);
    assert_transcribe_schedule(&records[0], &fixture);
    assert!(normalizer.records().is_empty());
    assert!(dispatch.records().is_empty());
    assert!(fixture.details(PAYLOAD_KEY).is_some());
    assert!(fixture.details(RESPONSE_COST_KEY).is_none());
}

fn assert_transcribe_schedule(record: &TranscribeRecord, fixture: &Fixture) {
    assert_eq!(record.request_method, "POST");
    assert_eq!(
        record.request_headers.get("x-amz-target").unwrap(),
        "AWSTranscribe.StartTranscriptionJob"
    );
    assert_eq!(
        record.response_body,
        Some(serde_json::from_str(r#"{"TranscriptionJob":{"JobName":"job-1"}}"#).unwrap())
    );
    assert_eq!(
        record.url_route,
        "https://transcribe.us-east-1.amazonaws.com/"
    );
    assert_eq!(record.result, "submitted");
    assert_eq!(record.start_time, start_time());
    assert_eq!(record.end_time, end_time());
    assert!(!record.cache_hit);
    assert_eq!(
        record.request_body,
        serde_json::from_str::<JsonMap>(r#"{"TranscriptionJobName":"job-1"}"#).unwrap()
    );
    assert!(Arc::ptr_eq(&record.log, &fixture.logging_obj.dispatch));
    assert_eq!(record.payload, fixture.state.payload.to_json());
    assert_eq!(
        record.kwargs.entries.get(STANDARD_PAYLOAD_KEY),
        Some(&fixture.state.payload.to_json())
    );
    assert_eq!(
        record.kwargs.entries.get("header_auth"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn transcribe_other_operation_normalizes() {
    let dispatch = RecordedDispatch::new();
    let mut fixture = Fixture::new(
        Arc::clone(&dispatch),
        "https://transcribe.us-east-1.amazonaws.com/",
    );
    fixture.custom_llm_provider = Some("transcribe".to_owned());
    fixture.upstream.request_headers =
        headers(&[("x-amz-target", "AWSTranscribe.GetTranscriptionJob")]);
    let normalizer = FakeNormalizer::returning(None, PassThroughLoggingKwargs::default());
    let (completion, _tinyfish, _assemblyai, transcribe) =
        quiet_completion(Arc::clone(&normalizer));

    completion.complete(fixture.input()).await.unwrap();

    assert!(transcribe.records().is_empty());
    assert_eq!(normalizer.records().len(), 1);
    assert_eq!(dispatch.records().len(), 1);
}

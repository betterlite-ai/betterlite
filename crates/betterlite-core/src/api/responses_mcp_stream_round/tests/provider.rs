fn assert_provider_params(params: &ParameterMap) {
    assert_eq!(params.get("model"), Some(&text_value("oracle-model")));
    assert_eq!(params.get("stream"), Some(&JsonValue::Bool(true)));
    assert_eq!(params.get("input"), Some(&text_value("hello")));
    assert_eq!(
        params.get("custom_llm_provider"),
        Some(&text_value("openai"))
    );
    assert!(matches!(params.get("tools"), Some(JsonValue::Array(items)) if items.len() == 1));
}

fn text_value(value: &str) -> JsonValue {
    JsonValue::Text(value.to_owned())
}

#[tokio::test]
async fn payload_events_decode_and_end_the_stream() {
    let created = lifecycle("response.created", "resp_1", Vec::new());
    let payload = serde_json::to_vec(&transcode::<_, Json>(&created).expect("the event converts"))
        .expect("the payload serializes");
    let frames = vec![Ok(payload), Ok(b"[DONE]".to_vec())];
    let mut events = PayloadEvents {
        source: Box::new(PrefetchedSource::new(frames)),
    };
    let decoded = events
        .next_event()
        .await
        .expect("a frame")
        .expect("a decoded event");
    assert_eq!(field(&decoded, "type"), Some(text("response.created")));
    assert!(events.next_event().await.is_none());
}
async fn assert_streaming_initial() {
    let params = r#"{"model":"oracle-model","input":"hello","tools":[{"type":"mcp","server_label":"srv"}],"custom_llm_provider":"openai","stream":false}"#;
    let mut streaming = build(params, None, Vec::new(), "[]");
    streaming
        .provider
        .script(ProviderAnswer::Stream(ProviderStream {
            stream: Box::new(ScriptedEvents::new(vec![lifecycle(
                "response.created",
                "resp_1",
                Vec::new(),
            )])),
            model: Some(String::from("oracle-model")),
            litellm_metadata: Some(Params::new()),
            custom_llm_provider: Some(String::from("openai")),
            label: String::from("ResponsesAPIStreamingIterator"),
        }));
    let first = streaming
        .round
        .next_step()
        .await
        .expect("the stream starts");
    assert_eq!(wire(&first).as_deref(), Some("response.created"));
    assert_provider_params(&streaming.provider.calls()[0]);
    assert_eq!(streaming.round.model, "oracle-model");
    assert!(streaming.round.litellm_metadata.is_empty());
    assert_eq!(
        streaming.round.custom_llm_provider.as_deref(),
        Some("openai")
    );
    let messages = streaming.log.messages();
    assert!(messages.contains(&String::from("Making LLM call with 1 tools")));
    assert!(messages.contains(&String::from(
        "Created base iterator: ResponsesAPIStreamingIterator"
    )));
}

async fn assert_failing_initial() {
    let mut failing = build("{}", None, discovery(&[IN_PROGRESS]), "[]");
    failing.provider.script(ProviderAnswer::Fail(StreamError {
        status_code: Some(500_u16),
        message: String::from("boom"),
    }));
    let queued = failing
        .round
        .next_step()
        .await
        .expect("the record comes first");
    assert_eq!(
        wire(&queued).as_deref(),
        Some("response.mcp_list_tools.in_progress")
    );
    let drained = failing.round.next_step().await.expect("the failure ends");
    assert!(matches!(drained, RoundStep::Finished));
    assert_eq!(
        failing.round.initial_creation_error,
        Some(StreamError {
            status_code: Some(500_u16),
            message: String::from("boom"),
        })
    );
    assert!(failing.log.messages().contains(&String::from(
        "Error creating initial response iterator: boom"
    )));
    assert!(
        failing
            .log
            .diagnostics()
            .iter()
            .any(|item| item.level == RoundLevel::Traceback)
    );
}

async fn assert_non_streaming_initial() {
    let mut complete = build("{}", None, Vec::new(), "[]");
    complete
        .provider
        .script(ProviderAnswer::Complete(response("resp_1", Vec::new())));
    let stopped = complete
        .round
        .next_step()
        .await
        .expect("a non-stream answer ends");
    assert!(matches!(stopped, RoundStep::Finished));
    assert_eq!(complete.round.phase, Phase::Finished);
    assert!(complete.round.base_iterator.is_none());
    assert!(complete.log.messages().contains(&String::from(
        "Got non-streaming response: ResponsesAPIResponse"
    )));
    assert!(
        complete
            .log
            .messages()
            .contains(&String::from("Making LLM call with 0 tools"))
    );
}

#[tokio::test]
async fn initial_provider_http_stream() {
    assert_streaming_initial().await;
    assert_non_streaming_initial().await;
    assert_failing_initial().await;
}

#[tokio::test]
async fn payload_failure_keeps_its_diagnostic() {
    let mut events = PayloadEvents {
        source: Box::new(PrefetchedSource::new(vec![Ok(b"not-json".to_vec())])),
    };
    let Some(Err(error)) = events.next_event().await else {
        panic!("a malformed provider payload reports a stream error");
    };
    assert_eq!(error.status_code, None);
    assert!(!error.message.is_empty());
}

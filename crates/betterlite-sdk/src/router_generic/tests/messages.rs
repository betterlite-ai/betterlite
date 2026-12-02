#[rstest]
#[case::messages("messages", json("7"), "the messages argument is not a list")]
#[case::max_tokens("max_tokens", json("1.5"), "the max_tokens argument is not an integer")]
#[case::stop_sequences(
    "stop_sequences",
    json("[1]"),
    "the stop_sequences argument is not a list of strings"
)]
#[case::stream("stream", text("yes"), "the stream argument is not a boolean")]
#[case::temperature(
    "temperature",
    text("warm"),
    "the temperature argument is not a number"
)]
#[case::tools("tools", text("x"), "the tools argument is not a list")]
#[case::api_base("api_base", json("7"), "the api_base argument is not a string")]
#[case::api_key("api_key", json("7"), "the api_key argument is not a string")]
#[tokio::test]
async fn generic_attempt_rejects_wrongly_typed_messages_fields(
    #[case] field: &str,
    #[case] value: Json,
    #[case] message: &str,
) {
    let test_harness = harness();
    let mut request = anthropic_request();
    request.insert(String::from(field), value);
    let error = call_error(test_harness.router.anthropic_messages(request).await);
    assert_eq!(cause_message(error), message);
}

#[tokio::test]
async fn generic_attempt_projects_the_messages_declared_fields() {
    let test_harness = harness();
    let request = request(&[
        ("model", text(GROUP)),
        ("messages", json(r#"[{"role":"user","content":"hi"}]"#)),
        ("max_tokens", json("64")),
        ("stream", Json::Bool(true)),
        ("temperature", json("0.5")),
        ("top_p", json("0.9")),
        ("top_k", json("5")),
        ("stop_sequences", json(r#"["stop"]"#)),
        ("tools", json(r#"[{"name":"lookup"}]"#)),
        ("tool_choice", json(r#"{"type":"auto"}"#)),
        ("system", text("be brief")),
        ("metadata", json(r#"{"user_id":"u1"}"#)),
        ("container", text("c-1")),
        ("thinking", json(r#"{"type":"enabled"}"#)),
        ("api_base", text("https://api.example")),
        ("api_key", text("sk-test")),
        ("client", json(r#"{"base_url":"https://client.example"}"#)),
        ("_litellm_messages_presanitized", Json::Bool(true)),
        (IS_ASYNC_KEY, Json::Bool(false)),
        ("hud", Json::Bool(true)),
    ]);
    let outcome = test_harness
        .router
        .anthropic_messages(request)
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"msg_1","type":"message"}"#));
    let inputs = lock(&test_harness.fakes.messages.inputs);
    let input = &inputs[0];
    assert_projected_messages_fields(input);
    assert_forwarded_messages_fields(input);
    drop(inputs);
}

fn assert_projected_messages_fields(input: &MessagesNativeCallInput) {
    assert_eq!(input.request.model, DEPLOYMENT_MODEL);
    assert_eq!(
        input.request.messages,
        vec![json(r#"{"role":"user","content":"hi"}"#)]
    );
    assert_eq!(input.request.max_tokens, Some(64));
    assert!(input.request.stream);
    assert_declared_message_options(input);
    assert_message_credentials(input);
}

fn assert_declared_message_options(input: &MessagesNativeCallInput) {
    assert_eq!(
        input.request.temperature.map(f64::to_bits),
        Some(0.5_f64.to_bits())
    );
    assert_eq!(
        input.request.top_p.map(f64::to_bits),
        Some(0.9_f64.to_bits())
    );
    assert_eq!(input.request.top_k, Some(5));
    assert_eq!(
        input.request.stop_sequences,
        Some(vec![String::from("stop")])
    );
    assert_eq!(
        input.request.tools,
        Some(vec![json(r#"{"name":"lookup"}"#)])
    );
    assert_eq!(input.request.tool_choice, Some(json(r#"{"type":"auto"}"#)));
    assert_eq!(input.request.system, Some(text("be brief")));
    assert_eq!(input.request.metadata, Some(json(r#"{"user_id":"u1"}"#)));
    assert_eq!(input.request.container, Some(text("c-1")));
    assert_eq!(input.request.thinking, Some(json(r#"{"type":"enabled"}"#)));
    assert_eq!(
        input.request.api_base.as_deref(),
        Some("https://api.example")
    );
    assert_eq!(input.request.custom_llm_provider.as_deref(), Some("openai"));
}

fn assert_message_credentials(input: &MessagesNativeCallInput) {
    let key = input.request.api_key.as_ref().expect("the api key is read");
    assert_eq!(key.expose_secret(), "sk-test");
    assert!(input.request.client.is_none());
    assert!(!input.request.presanitized);
    assert_eq!(input.settings, CallSettings::default());
}

fn assert_forwarded_messages_fields(input: &MessagesNativeCallInput) {
    let marker = Json::Bool(true);
    assert_eq!(
        input.forwarded.get("_litellm_messages_presanitized"),
        Some(&marker)
    );
    assert_eq!(input.forwarded.get("hud"), Some(&marker));
    assert_eq!(input.forwarded.get(IS_ASYNC_KEY), Some(&marker));
    assert_eq!(input.forwarded.get(MODEL), None);
    assert_eq!(input.forwarded.get("api_key"), None);
    assert_eq!(input.forwarded.get("client"), None);
}

#[tokio::test]
async fn generic_attempt_marks_the_messages_handler_async() {
    let test_harness = harness();
    let mut request = anthropic_request();
    request.insert(String::from(IS_ASYNC_KEY), Json::Bool(false));
    test_harness
        .router
        .anthropic_messages(request)
        .await
        .unwrap();
    let inputs = lock(&test_harness.fakes.messages.inputs);
    assert_eq!(
        inputs[0].forwarded.get(IS_ASYNC_KEY),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn generic_attempt_defaults_absent_and_null_messages_fields() {
    let test_harness = harness();
    let request = request(&[
        ("model", text(GROUP)),
        ("messages", json(r#"[{"role":"user","content":"hi"}]"#)),
        ("max_tokens", Json::Null),
        ("metadata", Json::Null),
        ("stop_sequences", Json::Null),
        ("stream", Json::Null),
        ("system", Json::Null),
        ("temperature", Json::Null),
        ("thinking", Json::Null),
        ("tool_choice", Json::Null),
        ("tools", Json::Null),
        ("top_k", Json::Null),
        ("top_p", Json::Null),
        ("container", Json::Null),
        ("api_base", Json::Null),
        ("api_key", Json::Null),
    ]);
    let outcome = test_harness
        .router
        .anthropic_messages(request)
        .await
        .unwrap();
    assert_eq!(body(outcome), json(r#"{"id":"msg_1","type":"message"}"#));
    let inputs = lock(&test_harness.fakes.messages.inputs);
    let input = &inputs[0];
    assert_null_messages_fields(input);
    drop(inputs);
}

fn assert_null_messages_fields(input: &MessagesNativeCallInput) {
    assert!(!input.request.stream);
    assert_eq!(input.request.max_tokens, None);
    assert_eq!(input.request.metadata, None);
    assert_eq!(input.request.stop_sequences, None);
    assert_eq!(input.request.system, None);
    assert_eq!(input.request.temperature, None);
    assert_eq!(input.request.thinking, None);
    assert_eq!(input.request.tool_choice, None);
    assert_eq!(input.request.tools, None);
    assert_eq!(input.request.top_k, None);
    assert_eq!(input.request.top_p, None);
    assert_eq!(input.request.container, None);
    assert_absent_credentials(input);
}

fn assert_absent_credentials(input: &MessagesNativeCallInput) {
    assert_eq!(input.request.api_base, None);
    assert!(input.request.api_key.is_none());
}

#[tokio::test]
async fn generic_attempt_bridges_the_messages_stream() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) =
        MessagesAnswer::Stream(vec![b"aa".to_vec(), b"bb".to_vec()]);
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"bb".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(stream.hidden_params(), HiddenParams::new());
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.messages(), None);
    assert_eq!(stream.model(), None);
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
}

#[tokio::test]
async fn generic_attempt_closes_the_messages_stream() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) =
        MessagesAnswer::Stream(vec![b"aa".to_vec(), b"bb".to_vec()]);
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    stream.close().await;
    assert_eq!(stream.next_chunk().await.unwrap(), None);
}

#[tokio::test]
async fn generic_attempt_maps_a_classified_stream_error() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) =
        MessagesAnswer::StreamError(plain_error("the stream broke"));
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    let error = stream.next_chunk().await.err().unwrap();
    assert!(cause_message(error).contains("the stream broke"));
}

#[tokio::test]
async fn generic_attempt_keeps_a_raised_stream_error_typed() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::StreamRaised(RaisedException {
        class: String::from("BadRequestError"),
        message: String::from("the messages are invalid"),
        status: Some(400_u16),
        kind: Some(String::from("invalid_request_error")),
        param: Some(String::from("messages")),
        code: Some(String::from("invalid_messages")),
    });
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    let stream_error = stream.next_chunk().await.err().unwrap();
    let failure = failed(stream_error);
    let FailureCause::Messages {
        class,
        error: original_error,
    } = &failure.cause
    else {
        panic!("a raised stream error keeps its class");
    };
    assert!(matches!(
        original_error.as_ref(),
        MessagesExecuteError::Raised(_)
    ));
    let metadata = class.metadata();
    assert_eq!(metadata.status_code, 400);
    assert_eq!(
        metadata.error_type,
        WireField::Text(String::from("invalid_request_error"))
    );
    assert_eq!(metadata.param, WireField::Text(String::from("messages")));
    assert_eq!(metadata.openai_code.as_deref(), Some("invalid_messages"));
    assert!(metadata.status_code != 429 && metadata.status_code < 500);
}

#[rstest]
#[case::bad_request(
    TransformError::Anthropic {
        message: String::from("bad effort"),
    },
    400_u16
)]
#[case::server_error(
    TransformError::Json(serde_json::from_str::<Json>("{").unwrap_err()),
    500_u16
)]
#[tokio::test]
async fn generic_attempt_keeps_a_transform_stream_error_status(
    #[case] transform: TransformError,
    #[case] status: u16,
) {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::StreamFailure;
    *lock(&test_harness.fakes.messages.stream_error) =
        Some(MessagesExecuteError::Transform(transform));
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    let failure = failed(stream.next_chunk().await.err().unwrap());
    let FailureCause::Messages { class, error } = &failure.cause else {
        panic!("a transform stream error keeps its class");
    };
    assert_eq!(class.metadata().status_code, status);
    assert!(matches!(error.as_ref(), MessagesExecuteError::Transform(_)));
}

#[tokio::test]
async fn generic_attempt_refreshes_stream_facts_before_returning_an_error() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::LiveError {
        updates: vec![LiveFacts {
            chunks: Some(vec![json(r#"{"delta":"buffered"}"#)]),
            messages: Some(vec![json(r#"{"role":"assistant"}"#)]),
            model: Some(String::from("buffered-model")),
            ..LiveFacts::default()
        }],
    };
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    stream.next_chunk().await.unwrap_err();
    assert_eq!(stream.chunks(), Some(vec![json(r#"{"delta":"buffered"}"#)]));
    assert_eq!(stream.model(), Some(String::from("buffered-model")));
}

#[tokio::test]
async fn generic_attempt_refreshes_stream_facts_when_read_is_cancelled() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::LivePending {
        updates: vec![LiveFacts {
            chunks: Some(vec![json(r#"{"delta":"buffered"}"#)]),
            messages: Some(vec![json(r#"{"role":"assistant"}"#)]),
            model: Some(String::from("buffered-model")),
            ..LiveFacts::default()
        }],
    };
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    {
        use std::future::Future as _;
        use std::task::{Context, Poll};
        let waker = noop_waker();
        let mut context = Context::from_waker(&waker);
        let mut read = pin!(stream.next_chunk());
        assert!(matches!(read.as_mut().poll(&mut context), Poll::Pending));
    };
    assert_eq!(stream.chunks(), Some(vec![json(r#"{"delta":"buffered"}"#)]));
    assert_eq!(
        stream.messages(),
        Some(vec![json(r#"{"role":"assistant"}"#)])
    );
    assert_eq!(stream.model(), Some(String::from("buffered-model")));
}

#[tokio::test]
async fn generic_attempt_carries_the_messages_stream_source() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::Stream(vec![b"aa".to_vec()]);
    let hidden = object(&[(
        "additional_headers",
        Json::Object(object(&[("x-amzn-requestid", text("req-1"))])),
    )]);
    *lock(&test_harness.fakes.messages.source.facts) = LiveFacts {
        hidden_params: hidden.clone(),
        has_buffered_provider_output: true,
        chunks: Some(vec![json(r#"{"delta":"a"}"#)]),
        messages: Some(vec![json(r#"{"role":"assistant"}"#)]),
        model: Some(String::from("bedrock-claude")),
    };
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    let wrapped = MessagesStream::new(stream);
    assert_eq!(wrapped.hidden_params(), hidden);
    assert!(wrapped.has_buffered_provider_output());
    let chunks = vec![json(r#"{"delta":"a"}"#)];
    assert_eq!(wrapped.chunks(), Some(chunks));
    let messages = vec![json(r#"{"role":"assistant"}"#)];
    assert_eq!(wrapped.messages(), Some(messages));
    assert_eq!(wrapped.model(), Some(String::from("bedrock-claude")));
}

#[tokio::test]
async fn generic_attempt_reads_the_messages_stream_live() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::LiveStream {
        chunks: vec![b"aa".to_vec(), b"bb".to_vec()],
        updates: vec![LiveFacts {
            hidden_params: object(&[("model_id", text("dep-deepseek"))]),
            has_buffered_provider_output: true,
            chunks: Some(vec![json(r#"{"delta":"a"}"#)]),
            messages: Some(vec![json(r#"{"role":"assistant"}"#)]),
            model: Some(String::from("bedrock-claude")),
        }],
    };
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(mut stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    assert!(stream.has_buffered_provider_output());
    assert_eq!(
        stream.hidden_params(),
        object(&[("model_id", text("dep-deepseek"))])
    );
    let chunks = vec![json(r#"{"delta":"a"}"#)];
    assert_eq!(stream.chunks(), Some(chunks));
    let messages = vec![json(r#"{"role":"assistant"}"#)];
    assert_eq!(stream.messages(), Some(messages));
    assert_eq!(stream.model(), Some(String::from("bedrock-claude")));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"bb".to_vec()));
}

#[tokio::test]
async fn generic_attempt_reads_source_updates_between_facts_without_polling() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::Stream(vec![b"aa".to_vec()]);
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    let GenericOutcome::Stream(stream) = outcome else {
        panic!("the messages answer is a stream");
    };
    *lock(&test_harness.fakes.messages.source.facts) = LiveFacts {
        hidden_params: HiddenParams::new(),
        has_buffered_provider_output: false,
        chunks: Some(vec![json(r#"{"delta":"new"}"#)]),
        messages: Some(vec![json(r#"{"role":"assistant"}"#)]),
        model: Some(String::from("updated-model")),
    };
    assert_eq!(stream.chunks(), Some(vec![json(r#"{"delta":"new"}"#)]));
    assert_eq!(
        stream.messages(),
        Some(vec![json(r#"{"role":"assistant"}"#)])
    );
    assert_eq!(stream.model(), Some(String::from("updated-model")));
}

#[tokio::test]
async fn generic_attempt_returns_a_messages_handler_error() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::Error(plain_error("bad messages"));
    let error = call_error(
        test_harness
            .router
            .anthropic_messages(anthropic_request())
            .await,
    );
    assert!(cause_message(error).contains("bad messages"));
    assert_eq!(counts(&test_harness.completion, GROUP).fail, 1);
}

#[tokio::test]
async fn generic_attempt_maps_a_messages_none_answer_to_null() {
    let test_harness = harness();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::None;
    let outcome = test_harness
        .router
        .anthropic_messages(anthropic_request())
        .await
        .unwrap();
    assert_eq!(body(outcome), Json::Null);
}

#[test]
fn messages_stream_copies_the_hidden_params() {
    let source = FakeStream {
        hidden: object(&[("model_id", text("primary-dep"))]),
        buffered: false,
        chunks: None,
        messages: None,
        model: None,
        items: VecDeque::new(),
        closed: Arc::new(AtomicBool::new(false)),
    };
    let stream = MessagesStream::new(Box::new(source));
    assert_eq!(
        stream.hidden_params(),
        object(&[("model_id", text("primary-dep"))])
    );
    assert!(!stream.fallback_headers_adopted);
}

#[test]
fn messages_stream_keeps_the_copied_hidden_params_after_adoption() {
    let source = FakeStream {
        hidden: object(&[("model_id", text("primary-dep"))]),
        buffered: false,
        chunks: None,
        messages: None,
        model: None,
        items: VecDeque::new(),
        closed: Arc::new(AtomicBool::new(false)),
    };
    let mut stream = MessagesStream::new(Box::new(source));
    let fallback = FakeStream {
        hidden: object(&[("model_id", text("fallback-dep"))]),
        buffered: false,
        chunks: None,
        messages: None,
        model: None,
        items: VecDeque::new(),
        closed: Arc::new(AtomicBool::new(false)),
    };
    stream.source = Box::new(fallback);
    stream.fallback_headers_adopted = true;
    assert_eq!(
        stream.hidden_params(),
        object(&[("model_id", text("primary-dep"))])
    );
    assert!(stream.fallback_headers_adopted);
}

#[test]
fn messages_stream_reads_the_four_source_fields() {
    let source = FakeStream {
        hidden: HiddenParams::default(),
        buffered: true,
        chunks: Some(vec![json(r#"{"delta":"a"}"#)]),
        messages: Some(vec![json(r#"{"role":"assistant"}"#)]),
        model: Some(String::from("dep-deepseek")),
        items: VecDeque::new(),
        closed: Arc::new(AtomicBool::new(false)),
    };
    let stream = MessagesStream::new(Box::new(source));
    assert!(stream.has_buffered_provider_output());
    let chunks = vec![json(r#"{"delta":"a"}"#)];
    assert_eq!(stream.chunks(), Some(chunks));
    let messages = vec![json(r#"{"role":"assistant"}"#)];
    assert_eq!(stream.messages(), Some(messages));
    assert_eq!(stream.model(), Some(String::from(DEPLOYMENT_MODEL)));
}

#[test]
fn messages_stream_reports_none_when_the_source_has_none() {
    let stream = MessagesStream::new(Box::new(FakeStream::default()));
    assert!(!stream.has_buffered_provider_output());
    assert_eq!(stream.chunks(), None);
    assert_eq!(stream.messages(), None);
    assert_eq!(stream.model(), None);
    assert_eq!(stream.hidden_params(), HiddenParams::new());
}

#[tokio::test]
async fn messages_stream_forwards_the_source_chunks() {
    let mut source = FakeStream::default();
    source.items.push_back(b"aa".to_vec());
    source.items.push_back(b"bb".to_vec());
    let closed = Arc::clone(&source.closed);
    let mut stream = MessagesStream::new(Box::new(source));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"aa".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), Some(b"bb".to_vec()));
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    stream.close().await;
    assert!(closed.load(Ordering::SeqCst));
}

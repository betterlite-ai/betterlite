use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;

const TEXT_MODEL: &str = "openai/gpt-3.5-turbo-instruct";
const TEXT_DELTA: &str = r#"data: {"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[{"text":"h","index":0,"finish_reason":null}]}"#;
const TEXT_USAGE: &str = concat!(
    r#"data: {"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}}"#,
    "\n\n"
);
const TEXT_ZERO_USAGE: &str = concat!(
    r#"data: {"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#,
    "\n\n"
);
const SHOW_USAGE: &str = r#","stream_options":{"include_usage":true}"#;
const HIDE_USAGE: &str = r#","stream_options":{"include_usage":false}"#;

fn text_stream_body(usage: &str, separate_stop: bool) -> String {
    let end = if separate_stop {
        concat!(
            r#"data: {"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[{"text":"i","index":0,"finish_reason":null}]}"#,
            "\n\n",
            r#"data: {"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[{"text":"","index":0,"finish_reason":"stop"}]}"#
        )
    } else {
        r#"data: {"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[{"text":"i","index":0,"finish_reason":"stop"}]}"#
    };
    format!("{TEXT_DELTA}\n\n{end}\n\n{usage}data: [DONE]\n\n")
}

#[derive(Debug, Clone, Copy)]
enum TextReply {
    Chunks(Option<i64>),
    Complete,
}

async fn run_async_text(
    (assembled, caches): (Assembled, RouterCaches),
    args: &str,
) -> (NativeRouter, PyResult<Py<PyAny>>) {
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let request = endpoints.0.parse("atext_completion", args).unwrap();
    (router, endpoints.0.run(request).await)
}

#[rstest]
#[case::reported(SHOW_USAGE, &[TEXT_USAGE], false, TextReply::Chunks(Some(12)), 12)]
#[case::hidden("", &[TEXT_USAGE], false, TextReply::Chunks(None), 12)]
#[case::excluded(HIDE_USAGE, &[TEXT_USAGE], false, TextReply::Chunks(None), 12)]
#[case::after_stop("", &[TEXT_USAGE], true, TextReply::Chunks(None), 12)]
#[case::missing(SHOW_USAGE, &[], false, TextReply::Chunks(Some(9)), 9)]
#[case::zero(SHOW_USAGE, &[TEXT_ZERO_USAGE], false, TextReply::Chunks(Some(0)), 0)]
#[case::hidden_zero("", &[TEXT_ZERO_USAGE], true, TextReply::Chunks(None), 0)]
#[case::last_report(HIDE_USAGE, &[TEXT_USAGE, TEXT_ZERO_USAGE], true, TextReply::Chunks(None), 12)]
#[case::merged(SHOW_USAGE, &[TEXT_USAGE, TEXT_ZERO_USAGE], true, TextReply::Chunks(Some(12)), 12)]
#[case::after_done("", &["data: [DONE]\n\n", TEXT_USAGE], true, TextReply::Chunks(None), 9)]
#[case::estimated("", &[], false, TextReply::Chunks(None), 9)]
#[case::complete("", &[TEXT_USAGE], true, TextReply::Complete, 12)]
#[case::complete_missing(SHOW_USAGE, &[], false, TextReply::Complete, 9)]
#[case::complete_zero(SHOW_USAGE, &[TEXT_ZERO_USAGE], false, TextReply::Complete, 0)]
#[tokio::test]
async fn endpoint_buffered_usage(
    #[case] options: &str,
    #[case] reports: &[&str],
    #[case] separate_stop: bool,
    #[case] output: TextReply,
    #[case] expected: i64,
) {
    Python::initialize();
    let body = text_stream_body(&reports.concat(), separate_stop);
    let server = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let model = "openai/gpt-3.5-turbo-instruct";
    let assembly = endpoint_assembly(model, &format!("http://{}/v1", server.address));
    let complete = matches!(output, TextReply::Complete);
    let args = format!(
        r#"{{"model":"g","prompt":"cat","stream":true,"complete_response":{complete}{options}}}"#
    );
    let (router, result) = run_async_text(assembly, &args).await;
    let answer = result.unwrap();
    let encoded = Python::attach(|py| answer.extract::<String>(py)).unwrap();
    assert_text_reply(&arguments(&encoded), output, expected);
    let upstream = server.finish().unwrap();
    assert!(upstream.line.starts_with("POST /v1/completions "));
    assert_eq!(
        arguments(&upstream.body).get("stream_options"),
        arguments(&args).get("stream_options")
    );
    assert_endpoint_attempt(&router, model, false, AttemptLeg::Async).await;
    assert_eq!(
        router
            .caches
            .counters
            .read(&endpoint_keys(model).tpm)
            .unwrap_or_default(),
        expected
    );
}

fn assert_text_reply(fields: &RequestMap, output: TextReply, tokens: i64) {
    assert!(!fields.contains_key("router_text_usage"));
    let TextReply::Chunks(visible) = output else {
        assert!(fields.contains_key("choices"));
        let usage = fields.get("usage").unwrap();
        assert_eq!(
            object_field(usage, "total_tokens"),
            Some(&Json::Number(Number::from(tokens)))
        );
        return;
    };
    assert_eq!(fields.get("kind"), Some(&Json::Text("chunks".to_owned())));
    let Some(Json::List(items)) = fields.get("chunks") else {
        panic!("missing text chunks")
    };
    let chunks = text_chunks(items);
    let reports = chunks.iter().filter_map(|item| item.usage.as_ref());
    assert_eq!(reports.count(), usize::from(visible.is_some()));
    let last = chunks.last().unwrap();
    assert_eq!(last.usage.as_ref().map(|usage| usage.total_tokens), visible);
}

fn text_chunks(items: &[Json]) -> Vec<StreamChunk> {
    items
        .iter()
        .map(|item| {
            let Json::Text(text) = item else {
                panic!("expected serialized text chunk")
            };
            serde_json::from_str(text).unwrap()
        })
        .collect()
}

#[tokio::test]
async fn endpoint_direct_text_stream() {
    let body = text_stream_body(TEXT_USAGE, true);
    let server = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let args = format!(
        r#"{{"arguments":{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","api_base":"http://{}/v1","stream":true}},"settings":{{"openai_key":"sk-test"}}}}"#,
        server.address
    );
    let answer = direct_text(&session, serde_json::from_str(&args).unwrap())
        .await
        .unwrap();
    let TextAnswer::Chunks { chunks } = answer else {
        panic!("direct stream returned a buffered answer");
    };
    let last = arguments(chunks.last().unwrap());
    assert!(!last.contains_key("usage"));
    let upstream = server.finish().unwrap();
    assert!(upstream.head.contains("Bearer sk-test"));
    assert_eq!(
        arguments(&upstream.body).get("stream"),
        Some(&Json::Bool(true))
    );
}

async fn assert_no_text_attempt(router: &NativeRouter) {
    let counters = &router.caches.counters;
    assert_eq!(counters.successes_for_minute("first"), 0);
    assert_eq!(counters.failures_for_minute("first"), 0);
    assert_eq!(counters.read(&endpoint_keys(TEXT_MODEL).rpm), None);
    assert_eq!(counters.read(&endpoint_keys(TEXT_MODEL).tpm), None);
    let reads = CooldownReads {
        service: Arc::clone(&router.caches.cooldowns),
    };
    assert!(reads.cooling(&["first".to_owned()]).await.is_empty());
}

#[tokio::test]
async fn endpoint_text_stream_limited() {
    Python::initialize();
    let limited = reply(
        "429 Too Many Requests",
        &[("content-type", "application/json"), ("Retry-After", "7")],
        r#"{"error":{"message":"rate limit reached","type":"rate_limit_error"}}"#,
    );
    let server = serve_each(vec![limited]).unwrap();
    let settings = format!(
        r#"{{"num_retries":1,"model_list":[{{"model_name":"g","litellm_params":{{"model":"{TEXT_MODEL}","tpm":100,"api_base":"http://{}/v1","api_key":"sk-test"}},"model_info":{{"id":"first"}}}}]}}"#,
        server.address
    );
    let args =
        r#"{"model":"g","prompt":"cat","stream":true,"num_retries":1,"max_retries":0,"timeout":1}"#;
    let (router, result) = run_async_text(assemble_endpoints(&settings), args).await;
    let payload = text_error_payload(&result.unwrap_err(), "rate limit reached");
    assert_text_error(&payload, "RateLimitError", 429, "");
    assert_eq!(server.finish().unwrap().len(), 1);
    assert_no_text_attempt(&router).await;
}

fn text_event(message: &str, ending: &str) -> Serving {
    let error = format!(r#"data: {{"error":{{"message":"{message}","type":"rate_limit_error"}}}}"#);
    let body = format!("{TEXT_DELTA}\n\n{error}{ending}");
    let headers = [("content-type", "text/event-stream"), ("retry-after", "7")];
    serve(reply("200 OK", &headers, &body), Duration::ZERO).unwrap()
}

#[rstest]
#[case::slow("slow down", "InternalServerError", 500, "internal_server_error")]
#[case::limited("Rate limit reached", "RateLimitError", 429, "throttling_error")]
#[case::timeout("Request timed out.", "Timeout", 408, "")]
#[tokio::test]
async fn endpoint_text_stream_error(
    #[case] message: &str,
    #[case] class: &str,
    #[case] status: u16,
    #[case] kind: &str,
) {
    let (router, result) = routed_text_stream(text_event(message, "\n\n")).await;
    let payload = text_error_payload(&result.unwrap_err(), message);
    assert_text_error(&payload, class, status, kind);
    assert!(!payload.contains_key("response_headers"));
    let cooled = assert_attempt_counts(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
    assert!(cooled.is_empty());
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm),
        None
    );
}

fn assert_text_error(payload: &RequestMap, class: &str, status: u16, kind: &str) {
    assert_eq!(payload.get("type"), Some(&Json::Text(class.to_owned())));
    assert_eq!(
        payload.get("status_code"),
        Some(&Json::Number(Number::from(status)))
    );
    if !kind.is_empty() {
        assert_eq!(
            object_field(payload.get("body").unwrap(), "type"),
            Some(&Json::Text(kind.to_owned()))
        );
    }
}

async fn text_policy_failure(body: &str, message: &str) -> (NativeRouter, RequestMap) {
    Python::initialize();
    let headers = [("content-type", "text/event-stream")];
    let server = serve(reply("200 OK", &headers, body), Duration::ZERO).unwrap();
    let settings = format!(
        r#"{{"num_retries":0,"model_list":[{{
            "model_name":"g",
            "litellm_params":{{"model":"{TEXT_MODEL}","tpm":100,"api_base":"http://{}/v1","api_key":"sk-test"}},
            "model_info":{{"id":"first","allowed_fails":3,"allowed_fails_policy":{{"InternalServerErrorAllowedFails":0}}}}
        }}]}}"#,
        server.address
    );
    let args = r#"{"model":"g","prompt":"cat","stream":true}"#;
    let (router, result) = run_async_text(assemble_endpoints(&settings), args).await;
    server.finish().unwrap();
    (router, text_error_payload(&result.unwrap_err(), message))
}

#[rstest]
#[case::syntax("invalid", "expected value")]
#[case::incomplete("{", "EOF")]
#[tokio::test]
async fn endpoint_text_malformed_json(#[case] data: &str, #[case] message: &str) {
    let body = format!("{TEXT_DELTA}\n\ndata: {data}\n\n");
    let (router, payload) = text_policy_failure(&body, message).await;
    assert_text_error(
        &payload,
        "InternalServerError",
        500,
        "internal_server_error",
    );
    let cooled = assert_attempt_counts(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
    assert!(cooled.is_empty());
}

#[rstest]
#[case::plain("repeat", "InternalServerError", 500, "internal_server_error")]
#[case::limited("Rate limit reached", "RateLimitError", 429, "throttling_error")]
#[tokio::test]
async fn endpoint_text_repetition(
    #[case] text: &str,
    #[case] class: &str,
    #[case] status: u16,
    #[case] kind: &str,
) {
    let delta = TEXT_DELTA.replace(r#""h""#, &format!(r#""{text}""#));
    let body = format!("{delta}\n\n").repeat(110);
    let (router, payload) = text_policy_failure(&body, "repeating the same chunk").await;
    assert_text_error(&payload, class, status, kind);
    if status == 429 {
        assert_eq!(
            object_field(payload.get("body").unwrap(), "code"),
            Some(&Json::Text("429".to_owned()))
        );
    }
    assert_endpoint_attempt(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
}

#[rstest]
#[case::error(
    r#"data: {"error":{"message":"slow down","type":"rate_limit_error"}}"#,
    9
)]
#[case::truncated(r#"data: {"error":{"message":"slow"#, 9)]
#[case::usage(TEXT_USAGE.trim_end(), 9)]
#[case::delivered(TEXT_USAGE, 12)]
#[case::zero(TEXT_ZERO_USAGE, 0)]
#[tokio::test]
async fn endpoint_text_stream_eof(#[case] tail: &str, #[case] tokens: i64) {
    let prefix = text_stream_body("", false);
    let body = format!("{}{tail}", prefix.trim_end_matches("data: [DONE]\n\n"));
    let headers = [("content-type", "text/event-stream")];
    let server = serve(reply("200 OK", &headers, &body), Duration::ZERO).unwrap();
    let (router, result) = routed_text_stream(server).await;
    assert_completed_text(&router, result, "stop", tokens).await;
}

async fn assert_completed_text(
    router: &NativeRouter,
    result: PyResult<Py<PyAny>>,
    reason: &str,
    tokens: i64,
) {
    let answer = result.unwrap();
    let encoded = Python::attach(|py| answer.extract::<String>(py)).unwrap();
    let fields = arguments(&encoded);
    assert_text_reply(&fields, TextReply::Chunks(Some(tokens)), tokens);
    let Some(Json::List(chunks)) = fields.get("chunks") else {
        panic!("missing completed text stream");
    };
    let parsed = text_chunks(chunks);
    let choices: Vec<_> = parsed.iter().flat_map(|chunk| &chunk.choices).collect();
    let text: String = choices
        .iter()
        .filter_map(|choice| choice.delta.content.as_deref())
        .collect();
    assert_eq!(text, "hi");
    let reasons: Vec<_> = choices
        .iter()
        .filter_map(|choice| choice.finish_reason.as_deref())
        .collect();
    assert_eq!(reasons, [reason]);
    assert_endpoint_attempt(router, TEXT_MODEL, false, AttemptLeg::Async).await;
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm),
        Some(tokens)
    );
}

#[rstest]
#[case::before_data(String::new())]
#[case::before_stop(format!("{TEXT_DELTA}\n\n"))]
#[case::first_error("data: {\"error\":{\"message\":\"slow down\"}}\n\n".to_owned())]
#[case::error_after_stop(text_stream_body("", false).replace("data: [DONE]", r#"data: {"error":{"message":"the request failed"}}"#))]
#[tokio::test]
async fn endpoint_text_stream_failure(#[case] body: String) {
    let (router, result) = routed_text_stream(disconnected(&body)).await;
    let error = result.unwrap_err();
    assert!(!error.to_string().is_empty());
    let cooled = assert_attempt_counts(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
    assert!(cooled.is_empty());
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm),
        None
    );
}

fn disconnected(body: &str) -> Serving {
    let mut response = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        &format!("{body}x"),
    );
    assert_eq!(response.pop(), Some(b'x'));
    serve(response, Duration::ZERO).unwrap()
}

#[rstest]
#[case::combined(false, "stop", "", 9)]
#[case::separate(true, "stop", TEXT_USAGE, 12)]
#[case::length(false, "length", "", 9)]
#[tokio::test]
async fn endpoint_text_stream_cut(
    #[case] separate: bool,
    #[case] reason: &str,
    #[case] usage: &str,
    #[case] tokens: i64,
) {
    let full = text_stream_body(usage, separate).replace(r#""stop""#, &format!(r#""{reason}""#));
    let body = full.strip_suffix("data: [DONE]\n\n").unwrap();
    let (router, result) = routed_text_stream(disconnected(body)).await;
    assert_completed_text(&router, result, reason, tokens).await;
}

#[rstest]
#[case::truncated(r#"data: {"error":{"message":"slow"#)]
#[case::done("data: [DONE]\n\n")]
#[tokio::test]
async fn endpoint_text_stream_empty(
    #[case] body: &str,
    #[values(true, false)] include_usage: bool,
) {
    Python::initialize();
    let server = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], body),
        Duration::ZERO,
    )
    .unwrap();
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", server.address));
    let options = if include_usage { SHOW_USAGE } else { "" };
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{options}}}"#);
    let (router, result) = run_async_text(assembly, &args).await;
    let encoded = Python::attach(|py| result.unwrap().extract::<String>(py)).unwrap();
    let fields = arguments(&encoded);
    let Some(Json::List(items)) = fields.get("chunks") else {
        panic!("expected closing chunk")
    };
    let parsed = text_chunks(items);
    assert_eq!(parsed.len(), if include_usage { 2 } else { 1 });
    let closing = parsed.first().unwrap();
    assert_eq!(
        closing.choices.first().unwrap().finish_reason.as_deref(),
        Some("stop")
    );
    assert!(parsed.iter().all(|chunk| chunk.usage.is_none()));
    assert_no_text_attempt(&router).await;
    server.finish().unwrap();
}

#[test]
fn endpoint_text_stream_unread() {
    let (server, mut stream) = text_source(TEXT_DELTA);
    let runtime = get_runtime();
    assert!(stream.chunks().is_none());
    assert!(stream.hidden_params().is_empty());
    assert!(!stream.has_buffered_provider_output());
    assert!(stream.messages().is_none());
    assert!(stream.model().is_none());
    runtime.block_on(stream.close());
    assert_eq!(runtime.block_on(stream.next_chunk()).unwrap(), None);
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn endpoint_text_stream_deadline() {
    use futures_util::future::join;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener as AsyncListener;
    use tokio::time::timeout;

    Python::initialize();
    let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{address}/v1"));
    let args = r#"{"model":"g","prompt":"cat","stream":true,"timeout":1}"#;
    let upstream = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0_u8; 4096];
        assert_ne!(socket.read(&mut buf).await.unwrap(), 0);
        let body = text_stream_body("", false);
        let headers = [("content-type", "text/event-stream")];
        let mut response = reply("200 OK", &headers, &body);
        response.truncate(
            response
                .len()
                .checked_sub("data: [DONE]\n\n".len())
                .unwrap(),
        );
        socket.write_all(&response).await.unwrap();
        socket
    };
    let call = join(upstream, run_async_text(assembly, args));
    let (_socket, (router, result)) = timeout(Duration::from_secs(10), call).await.unwrap();
    let payload = text_error_payload(&result.unwrap_err(), "Request timed out");
    assert_text_error(&payload, "Timeout", 408, "");
    let _cooled = assert_attempt_counts(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
}

#[tokio::test]
async fn endpoint_text_stream_no_retry() {
    Python::initialize();
    let error = r#"data: {"error":{"message":"invalid prompt","type":"invalid_request_error"}}"#;
    let body = format!("{TEXT_DELTA}\n\n{error}\n\n");
    let headers = [("content-type", "text/event-stream")];
    let server = serve_each(vec![reply("200 OK", &headers, &body)]).unwrap();
    let settings = format!(
        r#"{{"num_retries":1,"model_list":[
         {{"model_name":"g","litellm_params":{{"model":"{TEXT_MODEL}","tpm":100,"api_base":"http://{}/v1","api_key":"sk-test"}},"model_info":{{"id":"first"}}}}
        ]}}"#,
        server.address
    );
    let (assembled, caches) = assemble_endpoints(&settings);
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let args = r#"{"model":"g","prompt":"cat","stream":true,"num_retries":1,"timeout":1}"#;
    let request = endpoints.0.parse("atext_completion", args).unwrap();
    let error_result = endpoints.0.run(request).await.unwrap_err();
    assert!(error_result.to_string().contains("invalid prompt"));
    assert_eq!(server.finish().unwrap().len(), 1);
    let cooled = assert_attempt_counts(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
    assert!(cooled.is_empty());
}

fn text_error_payload(error: &PyErr, message: &str) -> RequestMap {
    assert!(error.to_string().contains(message));
    Python::attach(|py| arguments(error.value(py).str().unwrap().to_str().unwrap()))
}

async fn routed_text_stream(server: Serving) -> (NativeRouter, PyResult<Py<PyAny>>) {
    Python::initialize();
    let (assembled, caches) =
        endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", server.address));
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let args = r#"{"model":"g","prompt":"cat","stream":true,"max_retries":0,"stream_options":{"include_usage":true}}"#;
    let request = endpoints.0.parse("atext_completion", args).unwrap();
    let result = endpoints.0.run(request).await;
    let upstream = server.finish().unwrap();
    assert!(upstream.line.starts_with("POST /v1/completions "));
    (router, result)
}

fn text_open_error(name: &str, model: &str, address: SocketAddr) -> super::NativeErrorPayload {
    let args = arguments(&format!(
        r#"{{"model":"{model}","prompt":"cat","api_key":"sk-test","api_base":"http://{address}/v1","stream":true,"timeout":1}}"#
    ));
    let error = if name == "atext_completion" {
        let GenericOutcome::Stream(mut stream) = dispatch(name, args).unwrap() else {
            panic!("expected a deferred stream")
        };
        let runtime = get_runtime();
        let failed = runtime.block_on(stream.next_chunk()).unwrap_err();
        assert_eq!(runtime.block_on(stream.next_chunk()).unwrap(), None);
        failed
    } else {
        failure(name, args)
    };
    super::NativeErrorPayload::from_generic_error(&error)
}

#[rstest]
#[case::openai("atext_completion", TEXT_MODEL)]
#[case::inception("atext_completion", "text-completion-inception/mercury-coder")]
#[case::blocking("text_completion", TEXT_MODEL)]
fn endpoint_text_stream_invalid(#[case] name: &str, #[case] model: &str) {
    let body = r#"{"error":{"message":"invalid prompt","type":"invalid_request_error","param":"prompt","code":"invalid_value"}}"#;
    let server = serve(
        reply(
            "400 Bad Request",
            &[("content-type", "application/json")],
            body,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let payload = text_open_error(name, model, server.address);
    server.finish().unwrap();
    assert_eq!(payload.status_code, Some(400));
    assert_eq!(payload.kind, "BadRequestError");
    if name == "text_completion" {
        assert_eq!(payload.body, None);
        return;
    }
    assert_eq!(payload.llm_provider.as_deref(), Some("openai"));
    let Some(Json::Object(fields)) = payload.body else {
        panic!("missing provider error body")
    };
    assert_eq!(
        fields.get("type"),
        Some(&Json::Text("invalid_request_error".to_owned()))
    );
    assert_eq!(fields.get("param"), Some(&Json::Text("prompt".to_owned())));
    assert_eq!(
        fields.get("code"),
        Some(&Json::Text("invalid_value".to_owned()))
    );
}

#[rstest]
fn endpoint_text_stream_timeout(#[values("atext_completion", "text_completion")] name: &str) {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            TEXT_DELTA,
        ),
        Duration::from_secs(2),
    )
    .unwrap();
    let payload = text_open_error(name, TEXT_MODEL, server.address);
    server.finish().unwrap();
    assert_eq!(payload.kind, "Timeout");
    assert_eq!(payload.status_code, Some(408));
    assert_eq!(payload.response_headers, None);
}

#[rstest]
#[case::asynchronous("atext_completion", "APIConnectionError")]
#[case::blocking("text_completion", "InternalServerError")]
fn endpoint_text_stream_connect(#[case] name: &str, #[case] kind: &str) {
    let port = RefusedPort::bind().unwrap();
    let payload = text_open_error(name, TEXT_MODEL, port.address);
    assert_eq!(payload.kind, kind);
    assert_eq!(payload.status_code, Some(500));
    if name == "atext_completion" {
        assert_eq!(payload.body, None);
    }
}

fn collected_text(name: &str, args: RequestMap) -> Result<Box<Json>, GenericError> {
    let GenericOutcome::Stream(stream) = dispatch(name, args)? else {
        return Err(GenericError::from(plain_error(
            "expected a live text stream",
        )));
    };
    let answer = AsyncAnswer::Stream(Box::new(JsonStream(stream)));
    get_runtime().block_on(JsonStream::collect_text(answer))
}

fn text_source(body: &str) -> (Serving, Box<dyn GenericStream>) {
    let headers = [("content-type", "text/event-stream")];
    let server = serve(reply("200 OK", &headers, body), Duration::ZERO).unwrap();
    let args = arguments(&format!(
        r#"{{"model":"{TEXT_MODEL}","api_key":"sk-test","prompt":"cat","api_base":"http://{}/v1","stream":true}}"#,
        server.address
    ));
    let GenericOutcome::Stream(stream) = dispatch("atext_completion", args).unwrap() else {
        panic!("expected a live text stream")
    };
    (server, stream)
}

#[rstest]
#[case::invalid(r#"{"error":{"message":"invalid prompt"}}"#, "invalid prompt")]
#[case::malformed(r#"{"error":{"message":"slow"#, "EOF")]
#[case::missing_message(r#"{"error":{}}"#, "text completion stream failed")]
#[case::empty_message(r#"{"error":{"message":""}}"#, "text completion stream failed")]
fn endpoint_text_stream_delta(#[case] error: &str, #[case] message: &str) {
    let (server, mut stream) = text_source(&format!("{TEXT_DELTA}\n\ndata: {error}\n\n"));
    let runtime = get_runtime();
    let bytes = runtime.block_on(stream.next_chunk()).unwrap().unwrap();
    let text: String = serde_json::from_slice(&bytes).unwrap();
    assert!(text.contains(r#""content":"h""#));
    let failed = runtime.block_on(stream.next_chunk()).unwrap_err();
    assert!(failed.to_string().contains(message), "{failed}");
    assert_eq!(runtime.block_on(stream.next_chunk()).unwrap(), None);
    server.finish().unwrap();
}

fn text_deltas(count: u16) -> String {
    let mut body = String::new();
    for id in 0..count {
        let frame = TEXT_DELTA.replace(r#""h""#, &format!(r#""{id}""#));
        writeln!(&mut body, "{frame}\n").unwrap();
    }
    body
}

#[test]
fn text_usage_after_full_buffer() {
    let mut body = text_deltas(4095);
    body.push_str(TEXT_USAGE);
    let (server, mut stream) = text_source(&body);
    let mut chunks = 0_usize;
    let runtime = get_runtime();
    while runtime.block_on(stream.next_chunk()).unwrap().is_some() {
        chunks = chunks.checked_add(1).unwrap();
    }
    assert_eq!(chunks, 4096);
    assert!(stream.hidden_params().contains_key("usage"));
    let records = stream.chunks().unwrap();
    let usage = object_field(records.first().unwrap(), "usage").unwrap();
    assert_eq!(
        object_field(usage, "total_tokens"),
        Some(&Json::Number(Number::from(12_i64)))
    );
    server.finish().unwrap();
}

#[rstest]
#[case::reports(4096, 0, false)]
#[case::too_many(4097, 0, true)]
#[case::bytes(2048, 8192, false)]
#[case::too_large(2048, 8193, true)]
fn text_usage_history_limit(#[case] count: usize, #[case] size: usize, #[case] exceeds: bool) {
    let payload = TEXT_USAGE.strip_prefix("data: ").unwrap().trim_end();
    let pad = size.saturating_sub(payload.len());
    let report = format!("data: {payload}{}\n\n", " ".repeat(pad));
    let body = format!("{TEXT_DELTA}\n\n{}", report.repeat(count));
    let (server, stream) = text_source(&body);
    let answer = AsyncAnswer::Stream(Box::new(JsonStream(stream)));
    let result = get_runtime().block_on(JsonStream::collect_text(answer));
    if exceeds {
        let error = result.unwrap_err();
        assert!(
            error.to_string().contains("4096 chunks or 16 MiB"),
            "{error}"
        );
    } else {
        let Json::Object(fields) = *result.unwrap() else {
            panic!("missing text");
        };
        assert_text_reply(&fields, TextReply::Chunks(None), 12);
    }
    server.finish().unwrap();
}

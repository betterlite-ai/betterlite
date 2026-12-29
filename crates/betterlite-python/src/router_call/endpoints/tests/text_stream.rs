use crate::router_call::native::video_usage::Stamped;
use betterlite_http::error::HttpError;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_openai::stream::SseError;
use betterlite_openai::text_completion_execution::http::HttpCompletionConstructor;
use betterlite_openai::text_completion_transport::sdk::{
    ClientConstructor as _, HttpClientSource, RawCompletion, SdkArguments, SdkError,
    TextCompletionSdk as _,
};
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue as StreamValue, StreamChunk};
use pyo3_async_runtimes::tokio::{into_future, run};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener as AsyncListener, TcpStream as AsyncSocket};
use tokio::task::JoinSet;
use tokio::time::sleep;

const TEXT_MODEL: &str = "openai/gpt-3.5-turbo-instruct";
const TEXT_DELTA: &str = r#"data: {"id":"cmpl-1","object":"text_completion","model":"gpt-3.5-turbo-instruct","created":1,"choices":[{"text":"h","index":0,"finish_reason":null}]}"#;
const TEXT_USAGE: &str = "data: {\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"model\":\"gpt-3.5-turbo-instruct\",\"created\":1,\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":9,\"total_tokens\":12}}\n\n";
const TEXT_ZERO_USAGE: &str = "data: {\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"model\":\"gpt-3.5-turbo-instruct\",\"created\":1,\"choices\":[],\"usage\":{\"prompt_tokens\":0,\"completion_tokens\":0,\"total_tokens\":0}}\n\n";
const MULTIPLE_PROMPTS: &str = "TogetherAI does not support multiple prompts.";
const INTERNAL_KIND: &str = "internal_server_error";
const SHOW_USAGE: &str = r#","stream_options":{"include_usage":true}"#;
const HIDE_USAGE: &str = r#","stream_options":{"include_usage":false}"#;

fn text_stream_body(usage: &str, separate_stop: bool) -> String {
    let last = TEXT_DELTA.replace(r#""h""#, r#""i""#);
    let stopped = last.replace("null", r#""stop""#);
    let end = if separate_stop {
        let stop = stopped.replace(r#""i""#, r#""""#);
        format!("{last}\n\n{stop}")
    } else {
        stopped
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
) -> (NativeRouter, PyResult<RequestMap>) {
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let request = endpoints.0.parse("atext_completion", args).unwrap();
    let answer = endpoints.0.run(request).await;
    let complete = arguments(args).get("complete_response") == Some(&Json::Bool(true));
    let mut reads = JoinSet::new();
    reads.spawn_blocking(move || {
        let stream = answer?;
        Python::attach(|py| {
            if complete {
                return Ok(arguments(&stream.extract::<String>(py)?));
            }
            let mut chunks = Vec::new();
            let next = stream.bind(py).getattr("next_chunk")?;
            while let Some(text) = next.call0()?.extract::<Option<String>>()? {
                chunks.push(Json::Text(text));
            }
            let entry = ("chunks".to_owned(), Json::List(chunks));
            Ok(RequestMap::from([entry]))
        })
    });
    let collected = reads.join_next().await.unwrap().unwrap();
    (router, collected)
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
    let server = complete_sse(&text_stream_body(&reports.concat(), separate_stop));
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", server.address));
    let complete = matches!(output, TextReply::Complete);
    let args = format!(
        r#"{{"model":"g","prompt":"cat","stream":true,"complete_response":{complete}{options}}}"#
    );
    let (router, result) = run_async_text(assembly, &args).await;
    assert_text_reply(&result.unwrap(), output, expected);
    let upstream = server.finish().unwrap();
    assert!(upstream.line.starts_with("POST /v1/completions "));
    assert_eq!(
        arguments(&upstream.body).get("stream_options"),
        arguments(&args).get("stream_options")
    );
    assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
    let tokens = router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm);
    assert_eq!(tokens.unwrap_or_default(), expected);
}

fn assert_text_reply(fields: &RequestMap, output: TextReply, tokens: i64) {
    assert!(!fields.contains_key("router_text_usage"));
    let TextReply::Chunks(visible) = output else {
        assert!(fields.contains_key("choices"));
        let usage = fields.get("usage").unwrap();
        let total = Json::Number(Number::from(tokens));
        assert_eq!(object_field(usage, "total_tokens"), Some(&total));
        return;
    };
    let chunks = text_chunks(fields);
    let reports = chunks.iter().filter_map(|item| item.usage.as_ref());
    assert_eq!(reports.count(), usize::from(visible.is_some()));
    let last = chunks.last().unwrap();
    assert_eq!(last.usage.as_ref().map(|usage| usage.total_tokens), visible);
}

fn text_chunks(fields: &RequestMap) -> Vec<StreamChunk> {
    let Some(Json::List(items)) = fields.get("chunks") else {
        panic!("missing text chunks")
    };
    items
        .iter()
        .map(|item| serde_json::from_str(as_text(item).unwrap()).unwrap())
        .collect()
}

#[rstest]
#[case::calculated("", "0.0000225")]
#[case::reported(r#","cost":0.001"#, "0.001")]
#[tokio::test]
async fn endpoint_text_stream_details(#[case] cost: &str, #[case] expected: &str) {
    use betterlite_streaming::stream_chunk_shaping::usage_totals::resolve_provider_reported_cost;
    use rust_decimal::Decimal;
    let details = format!(
        r#""total_tokens":12,"prompt_tokens_details":{{"cached_tokens":2}},"completion_tokens_details":{{"reasoning_tokens":4}}{cost}"#
    );
    let usage = TEXT_USAGE.replace(r#""total_tokens":12"#, &details);
    let body = text_stream_body(&format!("{usage}{TEXT_ZERO_USAGE}"), true);
    let (router, result) = routed_text_stream(complete_sse(&body)).await;
    let fields = result.unwrap();
    assert_text_reply(&fields, TextReply::Chunks(Some(12)), 12);
    let chunks = text_chunks(&fields);
    let report = chunks.last().unwrap().usage.as_ref().unwrap();
    let prompt = report.prompt_tokens_details.as_ref().unwrap();
    let completion = report.completion_tokens_details.as_ref().unwrap();
    assert_eq!(prompt.cached_tokens, Some(2));
    let reasoning = completion.extra.get("reasoning_tokens");
    assert_eq!(reasoning.and_then(StreamValue::as_i64), Some(4));
    let actual = resolve_provider_reported_cost(report.cost.as_ref().unwrap());
    assert_eq!(actual, Some(expected.parse::<Decimal>().unwrap()));
    assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
    let tokens = router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm);
    assert_eq!(tokens, Some(12));
}

#[rstest]
#[case::chunks(complete_sse(&text_stream_body(TEXT_USAGE, true)), false)]
#[case::large_error(invalid_text(0x0010_0001), true)]
#[tokio::test]
async fn endpoint_direct_text_stream(#[case] server: Serving, #[case] invalid: bool) {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let args = format!(
        r#"{{"arguments":{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","api_base":"http://{}/v1","stream":true}},"settings":{{"openai_key":"sk-test"}}}}"#,
        server.address
    );
    let request = serde_json::from_str(&args).unwrap();
    let answer = direct_text(&session, request).await;
    let upstream = server.finish().unwrap();
    if invalid {
        assert!(matches!(answer, Err(error) if error.0.metadata().status_code == 400));
        return;
    }
    let TextAnswer::Chunks { chunks } = answer.unwrap() else {
        panic!("direct stream returned a buffered answer");
    };
    let last = arguments(chunks.last().unwrap());
    assert!(!last.contains_key("usage"));
    assert!(upstream.head.contains("Bearer sk-test"));
    let sent = arguments(&upstream.body);
    assert_eq!(sent.get("stream"), Some(&Json::Bool(true)));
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

fn retrying_text(address: SocketAddr) -> (Assembled, RouterCaches) {
    let settings = format!(
        r#"{{"num_retries":1,"model_list":[{{"model_name":"g","litellm_params":{{"model":"{TEXT_MODEL}","tpm":100,"rpm":10,"itpm":2000,"otpm":3000,"api_base":"http://{address}/v1","api_key":"sk-test"}},"model_info":{{"id":"first"}}}}]}}"#
    );
    assemble_endpoints(&settings)
}

fn routed_text_native(address: SocketAddr) -> (NativeRouter, Py<NativeRouterEndpoints>) {
    let (assembled, caches) = retrying_text(address);
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let native = Python::attach(|py| Py::new(py, endpoints)).unwrap();
    (router, native)
}

async fn open_routed_text(native: &Py<NativeRouterEndpoints>) -> PyResult<Py<PyAny>> {
    let args =
        r#"{"model":"g","prompt":"cat","stream":true,"num_retries":1,"max_retries":0,"timeout":1}"#;
    let response = Python::attach(|py| {
        let call =
            NativeRouterEndpoints::acall(native.clone_ref(py), py, "atext_completion", args)?;
        into_future(call)
    })?;
    response.await
}

async fn read_limited_text(address: SocketAddr, count: &AtomicUsize) {
    let (router, native) = routed_text_native(address);
    let unread = open_routed_text(&native).await.unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 0);
    let close = Python::attach(|py| into_future(unread.bind(py).call_method0("aclose")?)).unwrap();
    drop(close.await.unwrap());
    assert_eq!(count.load(Ordering::Relaxed), 0);
    let stream = open_routed_text(&native).await.unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 0);
    let read = Python::attach(|py| into_future(stream.bind(py).call_method0("anext_chunk")?));
    let payload = text_error_payload(&read.unwrap().await.unwrap_err(), "rate limit reached");
    assert_text_error(&payload, "RateLimitError", 429, "");
    assert_no_text_attempt(&router).await;
}

fn assert_text_route(stream: &Py<PyAny>, remaining: i64) {
    let raw = Python::attach(|py| {
        let value = stream.bind(py).call_method0("hidden_params")?;
        value.extract::<String>()
    });
    let hidden = arguments(&raw.unwrap());
    assert_eq!(hidden.get("model_id").and_then(as_text), Some("first"));
    let headers = hidden.get("additional_headers").unwrap();
    let value = |key| object_field(headers, key).unwrap();
    let number = |count: i64| Json::Number(Number::from(count));
    assert_eq!(value("x-litellm-model-group"), &Json::Text("g".to_owned()));
    assert_eq!(value("x-litellm-attempted-retries"), &number(0));
    assert_eq!(value("x-litellm-attempted-fallbacks"), &number(0));
    assert_eq!(object_field(headers, "x-litellm-fallback-errors"), None);
    let rate = |key, count| assert_eq!(value(key), &number(count));
    rate("x-ratelimit-limit-input-tokens", 2000);
    rate("x-ratelimit-remaining-input-tokens", 1993);
    rate("x-ratelimit-reset-input-tokens", 50);
    rate("x-ratelimit-limit-output-tokens", 3000);
    rate("x-ratelimit-remaining-output-tokens", 2989);
    rate("x-ratelimit-reset-output-tokens", 50);
    rate("x-ratelimit-limit-requests", 10);
    rate("x-ratelimit-remaining-requests", remaining);
    rate("x-ratelimit-limit-tokens", 100);
    rate("x-ratelimit-remaining-tokens", 85);
}

#[rstest]
#[case::fresh(None, 9)]
#[case::used(Some(1), 8)]
fn endpoint_text_stream_headers(#[case] used: Option<i64>, #[case] remaining: i64) {
    Python::initialize();
    let operation = async move {
        let upstream = complete_sse(&text_stream_body(TEXT_USAGE, false));
        let (router, native) = routed_text_native(upstream.address);
        let keys = endpoint_keys(TEXT_MODEL);
        let counters = &router.caches.counters;
        if let Some(count) = used {
            counters.write(&keys.rpm, count, None);
        }
        counters.write(&keys.tpm, 15, None);
        counters.write(&keys.tpm.replace(":tpm:", ":itpm:"), 7, None);
        counters.write(&keys.tpm.replace(":tpm:", ":otpm:"), 11, None);
        let stream = open_routed_text(&native).await?;
        assert_text_route(&stream, remaining);
        let read = Python::attach(|py| into_future(stream.bind(py).call_method0("anext_chunk")?))?;
        let first = read.await?;
        let raw = Python::attach(|py| first.extract::<String>(py))?;
        let chunk: StreamChunk = serde_json::from_str(&raw).unwrap();
        let delta = &chunk.choices.first().unwrap().delta;
        assert_eq!(delta.content.as_deref(), Some("h"));
        assert_text_route(&stream, remaining);
        let close = Python::attach(|py| into_future(stream.bind(py).call_method0("aclose")?))?;
        drop(close.await?);
        upstream.finish().unwrap();
        assert_eq!(counters.read(&keys.rpm), used);
        assert_eq!(counters.read(&keys.tpm), Some(15));
        assert_eq!(counters.successes_for_minute("first"), 0);
        assert_eq!(counters.failures_for_minute("first"), 0);
        Ok(())
    };
    Python::attach(|py| run(py, operation)).unwrap();
}

async fn assert_single_text_request<F>(response: &[u8], call: F)
where
    F: AsyncFnOnce(SocketAddr, &AtomicUsize),
{
    use futures_util::future::{Either, select};
    use std::pin::pin;
    let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let count = AtomicUsize::new(0);
    let provider = async {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert_ne!(socket.read(&mut [0_u8; 4096]).await.unwrap(), 0);
            count.fetch_add(1, Ordering::Relaxed);
            socket.write_all(response).await.unwrap();
        }
    };
    let request = pin!(call(address, &count));
    let serving = pin!(timeout(Duration::from_secs(10), provider));
    assert!(matches!(select(request, serving).await, Either::Left(_)));
    assert_eq!(count.load(Ordering::Relaxed), 1);
}

#[test]
fn endpoint_text_stream_limited() {
    Python::initialize();
    let operation = async {
        let limited = reply(
            "429 Too Many Requests",
            &[("content-type", "application/json"), ("Retry-After", "7")],
            r#"{"error":{"message":"rate limit reached","type":"rate_limit_error"}}"#,
        );
        assert_single_text_request(&limited, read_limited_text).await;
        Ok(())
    };
    Python::attach(|py| run(py, operation)).unwrap();
}

fn text_event(message: &str, ending: &str) -> Serving {
    let error = format!(r#"data: {{"error":{{"message":"{message}","type":"rate_limit_error"}}}}"#);
    let body = format!("{TEXT_DELTA}\n\n{error}{ending}");
    let headers = [("content-type", "text/event-stream"), ("retry-after", "7")];
    serve(reply("200 OK", &headers, &body), Duration::ZERO).unwrap()
}

#[rstest]
#[case::slow("slow down", ("InternalServerError", 500, INTERNAL_KIND))]
#[case::limited("Rate limit reached", ("RateLimitError", 429, "throttling_error"))]
#[case::timeout("Request timed out.", ("Timeout", 408, ""))]
#[tokio::test]
async fn endpoint_text_stream_error(#[case] message: &str, #[case] expected: (&str, u16, &str)) {
    let (class, status, kind) = expected;
    let (router, result) = routed_text_stream(text_event(message, "\n\n")).await;
    let payload = text_error_payload(&result.unwrap_err(), message);
    assert_text_error(&payload, class, status, kind);
    assert!(!payload.contains_key("response_headers"));
    assert_failed_text(&router).await;
}

fn assert_text_error(payload: &RequestMap, class: &str, status: u16, kind: &str) {
    assert_eq!(payload.get("type"), Some(&Json::Text(class.to_owned())));
    let code = Json::Number(Number::from(status));
    assert_eq!(payload.get("status_code"), Some(&code));
    if !kind.is_empty() {
        let body = payload.get("body").unwrap();
        assert_eq!(object_field(body, "type").and_then(as_text), Some(kind));
    }
}

async fn text_policy_failure(body: &str, message: &str) -> (NativeRouter, RequestMap) {
    Python::initialize();
    let server = complete_sse(body);
    let address = server.address;
    let settings = format!(
        r#"{{"num_retries":0,"model_list":[{{"model_name":"g",
        "litellm_params":{{"model":"{TEXT_MODEL}","tpm":100,"api_base":"http://{address}/v1","api_key":"sk-test"}},
        "model_info":{{"id":"first","allowed_fails":3,"allowed_fails_policy":{{"InternalServerErrorAllowedFails":0}}}}}}]}}"#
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
    assert_text_error(&payload, "InternalServerError", 500, INTERNAL_KIND);
    assert_failed_text(&router).await;
}

#[rstest]
#[case::plain("repeat", ("InternalServerError", 500, INTERNAL_KIND))]
#[case::limited("Rate limit reached", ("RateLimitError", 429, "throttling_error"))]
#[tokio::test]
async fn endpoint_text_repetition(#[case] text: &str, #[case] expected: (&str, u16, &str)) {
    let (class, status, kind) = expected;
    let delta = TEXT_DELTA.replace(r#""h""#, &format!(r#""{text}""#));
    let body = format!("{delta}\n\n").repeat(110);
    let (router, payload) = text_policy_failure(&body, "repeating the same chunk").await;
    assert_text_error(&payload, class, status, kind);
    if status == 429 {
        let error = payload.get("body").unwrap();
        assert_eq!(object_field(error, "code").and_then(as_text), Some("429"));
    }
    assert_endpoint_attempt(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
}

#[rstest]
#[case::error(r#"data: {"error":{"message":"slow down"}}"#, 9)]
#[case::truncated(r#"data: {"error":{"message":"slow"#, 9)]
#[case::usage(TEXT_USAGE.trim_end(), 9)]
#[case::delivered(TEXT_USAGE, 12)]
#[case::zero(TEXT_ZERO_USAGE, 0)]
#[tokio::test]
async fn endpoint_text_stream_eof(#[case] tail: &str, #[case] tokens: i64) {
    let prefix = text_stream_body("", false);
    let body = format!("{}{tail}", prefix.trim_end_matches("data: [DONE]\n\n"));
    let (router, result) = routed_text_stream(complete_sse(&body)).await;
    assert_text_done(&router, &result.unwrap(), "stop", tokens).await;
}

async fn assert_text_done(router: &NativeRouter, fields: &RequestMap, reason: &str, tokens: i64) {
    assert_text_reply(fields, TextReply::Chunks(Some(tokens)), tokens);
    let parsed = text_chunks(fields);
    let choices = parsed.iter().flat_map(|chunk| &chunk.choices);
    let deltas = choices
        .clone()
        .filter_map(|item| item.delta.content.as_deref());
    assert_eq!(deltas.collect::<String>(), "hi");
    let reasons = choices.filter_map(|choice| choice.finish_reason.as_deref());
    assert!(reasons.eq([reason]));
    assert_endpoint_attempt(router, TEXT_MODEL, false, AttemptLeg::Async).await;
    let charged = router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm);
    assert_eq!(charged, Some(tokens));
}

#[rstest]
#[case::before_data(disconnected(""), "the request failed")]
#[case::before_stop(disconnected(&format!("{TEXT_DELTA}\n\n")), "the request failed")]
#[case::first_error(complete_sse("data: {\"error\":{\"message\":\"slow\"}}\n\n"), "slow")]
#[case::error_after_stop(complete_sse(&text_stream_body("", false).replace("data: [DONE]", r#"data: {"error":{"message":"the request failed"}}"#)), "the request failed")]
#[tokio::test]
async fn endpoint_text_stream_failure(#[case] server: Serving, #[case] message: &str) {
    let (router, result) = routed_text_stream(server).await;
    assert_iteration_failure(&router, &result.unwrap_err(), message).await;
}

async fn assert_iteration_failure(router: &NativeRouter, error: &PyErr, message: &str) {
    let payload = text_error_payload(error, message);
    assert_text_error(&payload, "InternalServerError", 500, INTERNAL_KIND);
    let body = payload.get("body").unwrap();
    for field in ["param", "code"] {
        assert!(matches!(object_field(body, field), None | Some(Json::Null)));
    }
    assert_failed_text(router).await;
}

async fn assert_failed_text(router: &NativeRouter) {
    let cooled = assert_attempt_counts(router, TEXT_MODEL, true, AttemptLeg::Async).await;
    assert!(cooled.is_empty());
    let counters = &router.caches.counters;
    assert_eq!(counters.read(&endpoint_keys(TEXT_MODEL).tpm), None);
}

fn complete_sse(body: &str) -> Serving {
    let headers = [("content-type", "text/event-stream")];
    serve(reply("200 OK", &headers, body), Duration::ZERO).unwrap()
}

fn disconnected(body: &str) -> Serving {
    let headers = [("content-type", "text/event-stream")];
    let mut response = reply("200 OK", &headers, &format!("{body}x"));
    assert_eq!(response.pop(), Some(b'x'));
    serve(response, Duration::ZERO).unwrap()
}

#[rstest]
#[case::combined(text_stream_body("", false), "stop", 9)]
#[case::separate(text_stream_body(TEXT_USAGE, true), "stop", 12)]
#[case::length(text_stream_body("", false), "length", 9)]
#[tokio::test]
async fn endpoint_text_stream_cut(#[case] data: String, #[case] reason: &str, #[case] total: i64) {
    let full = data.replace(r#""stop""#, &format!(r#""{reason}""#));
    let body = full.strip_suffix("data: [DONE]\n\n").unwrap();
    let (router, result) = routed_text_stream(disconnected(body)).await;
    assert_text_done(&router, &result.unwrap(), reason, total).await;
}

#[rstest]
#[case::truncated(r#"data: {"error":{"message":"slow"#)]
#[case::done("data: [DONE]\n\n")]
#[tokio::test]
async fn endpoint_text_stream_empty(#[case] body: &str, #[values(true, false)] show_usage: bool) {
    Python::initialize();
    let server = complete_sse(body);
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", server.address));
    let options = if show_usage { SHOW_USAGE } else { "" };
    let args = format!(r#"{{"model":"g","prompt":"cat","stream":true{options}}}"#);
    let (router, result) = run_async_text(assembly, &args).await;
    let fields = result.unwrap();
    let parsed = text_chunks(&fields);
    assert_eq!(parsed.len(), if show_usage { 2 } else { 1 });
    let closing = parsed.first().unwrap().choices.first().unwrap();
    assert_eq!(closing.finish_reason.as_deref(), Some("stop"));
    assert!(parsed.iter().all(|chunk| chunk.usage.is_none()));
    assert_no_text_attempt(&router).await;
    server.finish().unwrap();
}

#[tokio::test]
async fn endpoint_text_stream_close() {
    use betterlite_sdk::router_completion::types::{AttemptScope, RouterStream as _};
    use betterlite_sdk::router_single_calls::AsyncCall;
    Python::initialize();
    let port = RefusedPort::bind().unwrap();
    let base = format!("http://{}/v1", port.address);
    let settings = format!(
        r#"{{"num_retries":0,"fallbacks":[{{"g":["backup"]}}],"model_list":[
        {{"model_name":"g","litellm_params":{{"model":"together_ai/model","api_key":"sk-test","api_base":"{base}"}},"model_info":{{"id":"primary"}}}},
        {{"model_name":"backup","litellm_params":{{"model":"{TEXT_MODEL}","api_key":"sk-test","api_base":"{base}"}},"model_info":{{"id":"first"}}}}
    ]}}"#
    );
    let (built, caches) = assemble_endpoints(&settings);
    let router = from_assembled(built, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap().0;
    let call = AsyncCall::TextCompletion("cat");
    let args = arguments(
        r#"{"stream":true,"litellm_system_prompt":"rules","include_fallback_errors":true}"#,
    );
    let scope = AttemptScope::default();
    let answer = endpoints.single.async_call("g", call, args, &scope).await;
    let AsyncAnswer::Stream(source) = answer.unwrap() else {
        panic!("missing text iterator")
    };
    let mut live = super::Live(source, endpoints.redactor);
    assert_text_fallback(&live.hidden_params());
    live.close().await;
    assert_eq!(live.next_chunk().await.unwrap(), None);
    assert_no_text_attempt(&router).await;
}

fn assert_text_fallback(hidden: &RequestMap) {
    use betterlite_router::fallback_observations::error_info::fallback_errors_from_headers;
    let Some(Json::Object(headers)) = hidden.get("additional_headers") else {
        panic!("missing fallback headers")
    };
    assert_eq!(hidden.get("model_id").and_then(as_text), Some("first"));
    assert_eq!(headers.get("x-ratelimit-limit-requests"), None);
    let count = Json::Number(Number::from(1_i64));
    assert_eq!(headers.get("x-litellm-attempted-fallbacks"), Some(&count));
    let failures = fallback_errors_from_headers(headers);
    assert_eq!(failures.len(), 1);
    let detail = failures.first().unwrap().get("message");
    assert!(detail.and_then(as_text).unwrap().contains(MULTIPLE_PROMPTS));
}

#[test]
fn endpoint_text_stream_transform() {
    let port = RefusedPort::bind().unwrap();
    let args = arguments(&format!(
        r#"{{"model":"together_ai/model","api_key":"sk-test","api_base":"http://{}/v1","prompt":"cat","litellm_system_prompt":"rules","stream":true}}"#,
        port.address
    ));
    let message = failure("atext_completion", args).to_string();
    assert!(message.contains(MULTIPLE_PROMPTS));
}

struct BufferedText;
#[async_trait]
impl GenericStream for BufferedText {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        Ok(None)
    }
    async fn close(&mut self) {}
    fn hidden_params(&self) -> RequestMap {
        RequestMap::new()
    }
    fn has_buffered_provider_output(&self) -> bool {
        true
    }
    fn messages(&self) -> Option<Vec<Json>> {
        Some(vec![Json::Text("cat".to_owned())])
    }
    fn model(&self) -> Option<String> {
        Some(TEXT_MODEL.to_owned())
    }
    fn chunks(&self) -> Option<Vec<Json>> {
        Some(vec![Json::Text("hi".to_owned())])
    }
}

#[test]
fn endpoint_text_stream_buffered() {
    let stream = Stamped(Box::new(BufferedText), RequestMap::new());
    assert!(stream.has_buffered_provider_output());
    assert_eq!(stream.messages(), BufferedText.messages());
    assert_eq!(stream.model(), BufferedText.model());
    assert_eq!(stream.chunks(), BufferedText.chunks());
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

#[derive(Clone, Copy, Debug)]
enum TextTail {
    Stalled,
    Corrupt,
    Progress,
    Cut,
}

async fn send_slow_limit(socket: &mut AsyncSocket, tail: TextTail) {
    let body = br#"{"error":{"message":"rate limit reached","type":"rate_limit_error"}}"#;
    let size = body.len();
    let head = format!("HTTP/1.1 429 Too Many Requests\r\nContent-Length: {size}\r\n\r\n");
    socket.write_all(head.as_bytes()).await.unwrap();
    for chunk in body.chunks(24) {
        socket.write_all(chunk).await.unwrap();
        match tail {
            TextTail::Cut => return socket.shutdown().await.unwrap(),
            TextTail::Stalled => return,
            TextTail::Progress => sleep(Duration::from_millis(600)).await,
            TextTail::Corrupt => panic!("gzip corruption requires a successful response"),
        }
    }
}

async fn send_bad_gzip(socket: &mut AsyncSocket, prefix: &str) {
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write as _;
    let encoding = b"Content-Encoding: gzip\r\n\r\n";
    socket.write_all(encoding).await.unwrap();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(prefix.as_bytes()).unwrap();
    let mut data = encoder.finish().unwrap();
    let trailer = data.len().checked_sub(8).unwrap();
    let (compressed, footer) = data.split_at_mut(trailer);
    *footer.first_mut().unwrap() ^= 1;
    socket.write_all(compressed).await.unwrap();
    sleep(Duration::from_millis(100)).await;
    socket.write_all(footer).await.unwrap();
}

async fn send_text_tail(socket: &mut AsyncSocket, tail: TextTail) {
    let body = text_stream_body("", false);
    let prefix = body.strip_suffix("data: [DONE]\n\n").unwrap();
    let head = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n";
    socket.write_all(head).await.unwrap();
    if matches!(tail, TextTail::Corrupt) {
        return send_bad_gzip(socket, prefix).await;
    }
    socket.write_all(b"\r\n").await.unwrap();
    for frame in prefix.split_inclusive("\n\n") {
        socket.write_all(frame.as_bytes()).await.unwrap();
        if matches!(tail, TextTail::Progress) {
            sleep(Duration::from_millis(600)).await;
        }
    }
    if matches!(tail, TextTail::Progress) {
        socket.write_all(b"data: [DONE]\n\n").await.unwrap();
    }
}

async fn timed_reply(listener: AsyncListener, limited: bool, tail: TextTail) -> AsyncSocket {
    let (mut socket, _) = listener.accept().await.unwrap();
    assert_ne!(socket.read(&mut [0_u8; 4096]).await.unwrap(), 0);
    if limited {
        send_slow_limit(&mut socket, tail).await;
    } else {
        send_text_tail(&mut socket, tail).await;
    }
    socket
}

#[rstest]
#[case::stalled(false, TextTail::Stalled, "deadline has elapsed")]
#[case::corrupt(false, TextTail::Corrupt, "the request failed")]
#[case::progress(false, TextTail::Progress, "")]
#[case::limited(true, TextTail::Progress, "rate limit reached")]
#[case::cut_limit(true, TextTail::Cut, "the request failed")]
#[case::stalled_limit(true, TextTail::Stalled, "deadline has elapsed")]
#[tokio::test]
async fn endpoint_text_stream_deadline(
    #[case] limited: bool,
    #[case] tail: TextTail,
    #[case] message: &str,
) {
    use futures_util::future::join;
    Python::initialize();
    let listener = AsyncListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{address}/v1"));
    let args = r#"{"model":"g","prompt":"cat","stream":true,"timeout":1,"stream_options":{"include_usage":true}}"#;
    let upstream = timed_reply(listener, limited, tail);
    let call = join(upstream, run_async_text(assembly, args));
    let (_socket, (router, result)) = timeout(Duration::from_secs(10), call).await.unwrap();
    if limited {
        let payload = text_error_payload(&result.unwrap_err(), message);
        if matches!(tail, TextTail::Progress) {
            assert_text_error(&payload, "RateLimitError", 429, "");
        } else {
            assert_text_error(&payload, "APIConnectionError", 500, "");
            assert_eq!(payload.get("body"), Some(&Json::Null));
        }
        assert_no_text_attempt(&router).await;
    } else if matches!(tail, TextTail::Progress) {
        assert_text_done(&router, &result.unwrap(), "stop", 9).await;
    } else {
        assert_iteration_failure(&router, &result.unwrap_err(), message).await;
    }
}

#[tokio::test]
async fn endpoint_text_stream_no_retry() {
    Python::initialize();
    let error = r#"data: {"error":{"message":"invalid prompt","type":"invalid_request_error"}}"#;
    let body = format!("{TEXT_DELTA}\n\n{error}\n\n");
    let headers = [("content-type", "text/event-stream")];
    let response = reply("200 OK", &headers, &body);
    assert_single_text_request(&response, async |address, _count| {
        let args = r#"{"model":"g","prompt":"cat","stream":true,"num_retries":1,"timeout":1}"#;
        let (router, result) = run_async_text(retrying_text(address), args).await;
        assert!(result.unwrap_err().to_string().contains("invalid prompt"));
        assert_failed_text(&router).await;
    })
    .await;
}

fn text_error_payload(error: &PyErr, message: &str) -> RequestMap {
    assert!(error.to_string().contains(message));
    Python::attach(|py| arguments(error.value(py).str().unwrap().to_str().unwrap()))
}

async fn routed_text_stream(server: Serving) -> (NativeRouter, PyResult<RequestMap>) {
    Python::initialize();
    let assembly = endpoint_assembly(TEXT_MODEL, &format!("http://{}/v1", server.address));
    let args = r#"{"model":"g","prompt":"cat","stream":true,"max_retries":0,"stream_options":{"include_usage":true}}"#;
    let (router, result) = run_async_text(assembly, args).await;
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

fn invalid_text(size: usize) -> Serving {
    let body = r#"{"error":{"message":"invalid prompt","type":"invalid_request_error","param":"prompt","code":"invalid_value"}}"#;
    let headers = [("content-type", "application/json")];
    let padding = " ".repeat(size.saturating_sub(body.len()));
    let response = reply("400 Bad Request", &headers, &format!("{padding}{body}"));
    serve(response, Duration::ZERO).unwrap()
}

#[rstest]
#[case::openai("atext_completion", TEXT_MODEL, 0)]
#[case::inception("atext_completion", "text-completion-inception/mercury-coder", 0)]
#[case::blocking("text_completion", TEXT_MODEL, 0)]
#[case::at_limit("atext_completion", TEXT_MODEL, 0x0010_0000)]
#[case::too_large("atext_completion", TEXT_MODEL, 0x0010_0001)]
#[case::large_blocking("text_completion", TEXT_MODEL, 0x0010_0001)]
fn endpoint_text_stream_invalid(#[case] name: &str, #[case] model: &str, #[case] size: usize) {
    let server = invalid_text(size);
    let payload = text_open_error(name, model, server.address);
    server.finish().unwrap();
    if size > 0x0010_0000 && name == "atext_completion" {
        assert_eq!(payload.status_code, Some(500));
        assert_eq!(payload.kind, "APIConnectionError");
        assert!(payload.message.contains("larger than 1048576 bytes"));
        assert_eq!(payload.body, None);
        return;
    }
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
    let text = |key: &str| fields.get(key).and_then(as_text);
    assert_eq!(text("type"), Some("invalid_request_error"));
    assert_eq!(text("param"), Some("prompt"));
    assert_eq!(text("code"), Some("invalid_value"));
}

#[test]
fn endpoint_text_stream_redirect() {
    let server = serve(reply("302 Found", &[], ""), Duration::ZERO).unwrap();
    let payload = text_open_error("atext_completion", TEXT_MODEL, server.address);
    server.finish().unwrap();
    assert_eq!(payload.kind, "APIError");
    assert_eq!(payload.status_code, Some(302));
    assert_eq!(payload.body, None);
}

#[rstest]
fn endpoint_text_stream_timeout(#[values("atext_completion", "text_completion")] name: &str) {
    let headers = [("content-type", "text/event-stream")];
    let response = reply("200 OK", &headers, TEXT_DELTA);
    let server = serve(response, Duration::from_secs(2)).unwrap();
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
        return Err(GenericError::from(plain_error("missing stream")));
    };
    let answer = AsyncAnswer::Stream(Box::new(JsonStream(stream)));
    get_runtime().block_on(JsonStream::collect_text(answer))
}

fn text_source(body: &str) -> (Serving, Box<dyn GenericStream>) {
    let server = complete_sse(body);
    let args = arguments(&format!(
        r#"{{"model":"{TEXT_MODEL}","api_key":"sk-test","prompt":"cat","api_base":"http://{}/v1","stream":true}}"#,
        server.address
    ));
    let GenericOutcome::Stream(stream) = dispatch("atext_completion", args).unwrap() else {
        panic!("expected a live text stream")
    };
    (server, Box::new(Stamped(stream, RequestMap::new())))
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
    let total = Json::Number(Number::from(12_i64));
    assert_eq!(object_field(usage, "total_tokens"), Some(&total));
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
        let message = result.unwrap_err().to_string();
        assert!(message.contains("4096 chunks or 16 MiB"), "{message}");
    } else {
        let Json::Object(fields) = *result.unwrap() else {
            panic!("missing text");
        };
        assert_eq!(fields.get("kind").and_then(as_text), Some("chunks"));
        assert_text_reply(&fields, TextReply::Chunks(None), 12);
    }
    server.finish().unwrap();
}

#[tokio::test]
async fn endpoint_text_stream_http_facts() {
    use futures_util::StreamExt as _;
    let server = disconnected("");
    let constructor = HttpCompletionConstructor {
        client: outbound_client(&BTreeMap::new()).unwrap(),
        authorization: Some(SecretString::from("Bearer sk-test")),
        facts: Arc::default(),
    };
    let args = SdkArguments {
        api_key: None,
        base_url: Some(format!("http://{}/v1", server.address)),
        timeout: 5.0,
        max_retries: None,
        organization: Some("example".to_owned()),
        http_client: HttpClientSource::AClientSession,
    };
    let sdk = constructor.construct(&args, ClientKind::Asynchronous);
    let client = sdk.unwrap().unwrap();
    let data =
        serde_json::from_str(r#"{"stream":true,"model":"instruct","prompt":"cat"}"#).unwrap();
    let RawCompletion::Stream {
        status, mut body, ..
    } = client.create(&data).await.unwrap()
    else {
        panic!("expected HTTP stream")
    };
    assert_eq!(status, 200);
    let error = body.next().await.unwrap().unwrap_err();
    assert!(matches!(
        error,
        SdkError::Sse(SseError::Body(HttpError::Request(_)))
    ));
    let head = server.finish().unwrap().head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer sk-test"));
    assert!(head.contains("openai-organization: example"));
    let facts = constructor.facts.lock().unwrap();
    let headers = &facts.as_ref().unwrap().headers;
    assert_eq!(headers.get("content-type").unwrap(), "text/event-stream");
}

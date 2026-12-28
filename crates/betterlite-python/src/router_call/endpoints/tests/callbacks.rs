use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_create::execute::mock_responses_api_response;
use betterlite_error::openai::{OpenaiExceptionInput, map_openai_exception};
use betterlite_http_fixture::server::Serving;
use betterlite_logging::payload::response::object_field;
use betterlite_openai::api::responses_objects::ResponseApiUsage;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::attempts::AttemptLeg;
use betterlite_router_ports::router_caches::scheduler::request_scheduler;
use betterlite_sdk::router_call_contract::GenericCallExecutor;
use betterlite_test_ports::refused_port::RefusedPort;
use std::net::SocketAddr;

use super::wiring::factory_leg;
use super::{NativeRouter, NativeRouterEndpoints};
use crate::moderation::text::{TextAnswer, call as direct_text};
use crate::router_call::assembly::{Assembled, AssemblyInput, assemble};
use crate::router_call::native::from_assembled;
use crate::router_call::settings::parse_with_environment;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::keys::{UsageKeys, usage_keys};
use betterlite_router_ports::router_caches::reads::CooldownReads;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;
use chrono::{DateTime, FixedOffset};

#[rstest]
#[case::video("video_content", AttemptLeg::Sync)]
#[case::async_video("avideo_content", AttemptLeg::Async)]
#[case::vector("vector_store_search", AttemptLeg::Sync)]
#[case::interaction("create_interaction", AttemptLeg::Async)]
fn endpoint_factory_legs(#[case] name: &str, #[case] expected: AttemptLeg) {
    assert_eq!(factory_leg(name), expected);
}

struct Served;

#[async_trait]
impl GenericCallExecutor for Served {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        Ok(GenericOutcome::Json(Json::Text(request.call_type)))
    }
}

struct EndpointClock;
impl WrapperClock for EndpointClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-03-03T08:13:10+02:00").unwrap()
    }
    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}

const CHAT_MODEL: &str = "openai/gpt-4o";
const CHAT_BODY: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","model":"gpt-4o","created":7,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}}"#;

fn endpoint_assembly(model: &str, base: &str) -> (Assembled, RouterCaches) {
    let settings = format!(
        r#"{{"num_retries":0,"model_list":[
        {{"model_name":"g","litellm_params":{{"model":"{model}","tpm":100,"api_base":"{base}","api_key":"sk-test","order":1}},"model_info":{{"id":"first"}}}},
        {{"model_name":"g","litellm_params":{{"model":"openai/gpt-4o-mini","tpm":100,"order":2}},"model_info":{{"id":"second"}}}}
    ]}}"#
    );
    let config = parse_with_environment(&settings, BTreeMap::new()).unwrap();
    let caches = RouterCaches::new(&config.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let scheduler = request_scheduler(&config.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let assembled = assemble(AssemblyInput {
        config,
        client: outbound_client(&BTreeMap::new()).unwrap(),
        caches: caches.clone(),
        tool_calls: Arc::new(NativeToolCalls::new().unwrap()),
        scheduler,
        clock: Arc::new(EndpointClock),
        runtime: get_runtime().handle().clone(),
    })
    .unwrap();
    (assembled, caches)
}

#[tokio::test]
async fn endpoint_generic_callbacks() {
    let (mut assembled, caches) = endpoint_assembly(CHAT_MODEL, "http://localhost/v1");
    let services = &mut assembled.endpoints;
    services
        .entries
        .push(("probe".to_owned(), Arc::new(Served)));
    let router = from_assembled(assembled, caches).unwrap();
    let request = GenericRequest {
        call_type: "probe".to_owned(),
        args: serde_json::from_str(r#"{"model":"g"}"#).unwrap(),
        logging: None,
        caller: None,
    };
    let answer = router.generic.generic_call(request).await.unwrap();
    assert!(matches!(answer, GenericOutcome::Json(Json::Text(name)) if name == "probe"));
    assert_eq!(router.caches.counters.successes_for_minute("first"), 1);
}

#[test]
fn endpoint_metadata_limit() {
    let limit = TransportLimits::DEFAULT.body_bytes;
    let mut body = r#"{"model":"g","litellm_metadata":{"nested":{"extra":""#.to_owned();
    let end = r#""}}}"#;
    let fill = limit
        .checked_sub(body.len())
        .unwrap()
        .checked_sub(end.len())
        .unwrap();
    body.push_str(&"x".repeat(fill));
    body.push_str(end);
    Request::parse("aresponses", &body).unwrap();
    body.push(' ');
    let error = Request::parse("aresponses", &body).unwrap_err();
    assert!(error.to_string().contains("16 MiB"));
    Python::initialize();
    let (assembled, caches) = endpoint_assembly(CHAT_MODEL, "http://localhost/v1");
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    Python::attach(|py| {
        let binding = Py::new(py, endpoints).unwrap();
        let rejected = binding
            .bind(py)
            .call_method1("acall", ("aresponses", body.as_str()))
            .unwrap_err();
        assert!(rejected.to_string().contains("16 MiB"));
    });
}

struct Denied;
#[async_trait]
impl GenericCallExecutor for Denied {
    async fn call(&self, _request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let class = map_openai_exception(&OpenaiExceptionInput {
            model: CHAT_MODEL.to_owned(),
            custom_llm_provider: "openai".to_owned(),
            error_str: "rate limited".to_owned(),
            status_code: Some(429),
            status_code_is_synthesized: false,
            message: None,
            body: None,
        });
        Err(GenericError::from(class))
    }
}

fn endpoint_keys(model: &str) -> UsageKeys {
    usage_keys("first", model, EndpointClock.now().to_utc())
}

async fn assert_endpoint_attempt(
    router: &NativeRouter,
    model: &str,
    failed: bool,
    leg: AttemptLeg,
) {
    let cooled = assert_attempt_counts(router, model, failed, leg).await;
    assert_eq!(
        cooled,
        if failed {
            vec!["first".to_owned()]
        } else {
            Vec::new()
        }
    );
}

async fn assert_attempt_counts(
    router: &NativeRouter,
    model: &str,
    failed: bool,
    leg: AttemptLeg,
) -> Vec<String> {
    let counters = &router.caches.counters;
    assert_eq!(counters.successes_for_minute("first"), i64::from(!failed));
    assert_eq!(counters.failures_for_minute("first"), i64::from(failed));
    assert_eq!(counters.successes_for_minute("second"), 0);
    assert_eq!(counters.failures_for_minute("second"), 0);
    assert_eq!(
        counters.read(&endpoint_keys(model).rpm),
        (leg == AttemptLeg::Async).then_some(1)
    );
    let reads = CooldownReads {
        service: Arc::clone(&router.caches.cooldowns),
    };
    reads
        .cooling(&["first".to_owned(), "second".to_owned()])
        .await
}

#[rstest]
#[case::blocking("embedding", AttemptLeg::Sync)]
#[case::single("aembedding", AttemptLeg::Async)]
#[case::batch("acreate_batch", AttemptLeg::Async)]
#[case::video("video_content", AttemptLeg::Sync)]
#[case::dispatch("avideo_content", AttemptLeg::Async)]
#[case::factory("avector_store_create", AttemptLeg::Async)]
#[tokio::test]
async fn endpoint_wired_calls(
    #[case] name: &str,
    #[case] leg: AttemptLeg,
    #[values(true, false)] failed: bool,
) {
    Python::initialize();
    let (mut assembled, caches) = endpoint_assembly(CHAT_MODEL, "http://localhost/v1");
    let entries = &mut assembled.endpoints.entries;
    let (_, executor) = entries.iter_mut().find(|(kind, _)| kind == name).unwrap();
    *executor = if failed {
        Arc::new(Denied)
    } else {
        Arc::new(Served)
    };
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let body = r#"{"model":"g","input":"hello","video_id":"id"}"#;
    let answer = if name == "avector_store_create" {
        endpoints
            .0
            .factory
            .call(name, arguments(body))
            .await
            .is_err()
    } else {
        let request = endpoints.0.parse(name, body).unwrap();
        endpoints.0.run(request).await.is_err()
    };
    assert_eq!(answer, failed);
    assert_endpoint_attempt(&router, CHAT_MODEL, failed, leg).await;
}

#[rstest]
#[case::served("200 OK", CHAT_BODY, false)]
#[case::limited(
    "429 Too Many Requests",
    r#"{"error":{"message":"rate limit reached","type":"rate_limit_error"}}"#,
    true
)]
#[tokio::test]
async fn endpoint_chat_handoff(#[case] status: &str, #[case] body: &str, #[case] failed: bool) {
    Python::initialize();
    let server = serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let (assembled, caches) =
        endpoint_assembly(CHAT_MODEL, &format!("http://{}/v1", server.address));
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let request = endpoints
        .0
        .parse(
            "atext_completion",
            r#"{"model":"g","prompt":"cat","max_retries":0}"#,
        )
        .unwrap();
    let result = endpoints.0.run(request).await;
    assert_eq!(result.is_err(), failed);
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .starts_with("POST /v1/chat/completions ")
    );
    assert_endpoint_attempt(&router, CHAT_MODEL, failed, AttemptLeg::Async).await;
    assert_eq!(
        router
            .caches
            .counters
            .read(&endpoint_keys(CHAT_MODEL).tpm)
            .unwrap_or_default(),
        if failed { 0 } else { 12 }
    );
}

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

#[rstest]
#[case::reported(SHOW_USAGE, &[TEXT_USAGE], false, TextReply::Chunks(Some(12)), 12)]
#[case::hidden("", &[TEXT_USAGE], false, TextReply::Chunks(None), 12)]
#[case::excluded(HIDE_USAGE, &[TEXT_USAGE], false, TextReply::Chunks(None), 12)]
#[case::after_stop("", &[TEXT_USAGE], true, TextReply::Chunks(None), 12)]
#[case::missing(SHOW_USAGE, &[], false, TextReply::Chunks(Some(0)), 9)]
#[case::zero(SHOW_USAGE, &[TEXT_ZERO_USAGE], false, TextReply::Chunks(Some(0)), 0)]
#[case::hidden_zero("", &[TEXT_ZERO_USAGE], true, TextReply::Chunks(None), 0)]
#[case::last_report(HIDE_USAGE, &[TEXT_USAGE, TEXT_ZERO_USAGE], true, TextReply::Chunks(None), 12)]
#[case::after_done("", &["data: [DONE]\n\n", TEXT_USAGE], true, TextReply::Chunks(None), 9)]
#[case::estimated("", &[], false, TextReply::Chunks(None), 9)]
#[case::complete("", &[TEXT_USAGE], true, TextReply::Complete, 12)]
#[case::complete_missing(SHOW_USAGE, &[], false, TextReply::Complete, 9)]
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
    let (assembled, caches) = endpoint_assembly(model, &format!("http://{}/v1", server.address));
    let router = from_assembled(assembled, caches).unwrap();
    let endpoints = NativeRouterEndpoints::new(&router).unwrap();
    let complete = matches!(output, TextReply::Complete);
    let args = format!(
        r#"{{"model":"g","prompt":"cat","stream":true,"complete_response":{complete}{options}}}"#
    );
    let request = endpoints.0.parse("atext_completion", &args).unwrap();
    let result = endpoints.0.run(request).await.unwrap();
    let encoded = Python::attach(|py| result.extract::<String>(py)).unwrap();
    let fields = arguments(&encoded);
    assert_text_reply(&fields, output, expected);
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
    let Some(Json::Text(last)) = items.last() else {
        panic!("missing closing chunk")
    };
    let chunk = arguments(last);
    let reported = chunk
        .get("usage")
        .and_then(|value| object_field(value, "total_tokens"));
    let expected = visible.map(|total| Json::Number(Number::from(total)));
    assert_eq!(reported, expected.as_ref());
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

#[tokio::test]
async fn endpoint_text_stream_limited() {
    let server = serve(
        reply(
            "429 Too Many Requests",
            &[("content-type", "application/json"), ("Retry-After", "7")],
            r#"{"error":{"message":"rate limit reached","type":"rate_limit_error"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let (router, result) = routed_text_stream(server).await;
    let payload = text_error_payload(&result.unwrap_err(), "rate limit reached");
    assert_eq!(
        payload.get("type"),
        Some(&Json::Text("RateLimitError".to_owned()))
    );
    assert_endpoint_attempt(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
    let reads = CooldownReads {
        service: Arc::clone(&router.caches.cooldowns),
    };
    assert_eq!(
        reads.min_cooldown(&["first".to_owned()]).to_bits(),
        7.0_f64.to_bits()
    );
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
#[tokio::test]
async fn endpoint_text_stream_error(
    #[case] message: &str,
    #[case] class: &str,
    #[case] status: u16,
    #[case] kind: &str,
) {
    let (router, result) = routed_text_stream(text_event(message, "\n\n")).await;
    let payload = text_error_payload(&result.unwrap_err(), message);
    assert_eq!(payload.get("type"), Some(&Json::Text(class.to_owned())));
    assert_eq!(
        payload.get("status_code"),
        Some(&Json::Number(Number::from(status)))
    );
    assert_eq!(
        object_field(payload.get("body").unwrap(), "type"),
        Some(&Json::Text(kind.to_owned()))
    );
    assert!(!payload.contains_key("response_headers"));
    let cooled = assert_attempt_counts(&router, TEXT_MODEL, true, AttemptLeg::Async).await;
    assert!(cooled.is_empty());
    assert_eq!(
        router.caches.counters.read(&endpoint_keys(TEXT_MODEL).tpm),
        None
    );
}

#[tokio::test]
async fn endpoint_text_stream_eof() {
    let (router, result) = routed_text_stream(text_event("slow down", "")).await;
    let answer = result.unwrap();
    let encoded = Python::attach(|py| answer.extract::<String>(py)).unwrap();
    let fields = arguments(&encoded);
    let Some(Json::List(chunks)) = fields.get("chunks") else {
        panic!("missing completed text stream");
    };
    assert!(
        matches!(chunks.first(), Some(Json::Text(first)) if first.contains(r#""content":"h""#))
    );
    assert!(
        matches!(chunks.last(), Some(Json::Text(last)) if last.contains(r#""finish_reason":"stop""#))
    );
    assert_endpoint_attempt(&router, TEXT_MODEL, false, AttemptLeg::Async).await;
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
    let args = r#"{"model":"g","prompt":"cat","stream":true,"max_retries":0}"#;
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
    let error = failure(name, args);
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

#[test]
fn endpoint_text_stream_timeout() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            TEXT_DELTA,
        ),
        Duration::from_secs(2),
    )
    .unwrap();
    let payload = text_open_error("atext_completion", TEXT_MODEL, server.address);
    server.finish().unwrap();
    assert_eq!(payload.kind, "Timeout");
    assert_eq!(payload.status_code, Some(408));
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

const RELAY_STREAM: &str = concat!(
    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":7,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#,
    "\n\n",
    r#"data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":7,"model":"gpt-4o","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}}"#,
    "\n\ndata: [DONE]\n\n"
);

async fn endpoint_response_stream(
    content_type: &str,
    body: &str,
    args: &str,
) -> (NativeRouter, Box<dyn GenericStream>, Serving) {
    let server = serve(
        reply("200 OK", &[("content-type", content_type)], body),
        Duration::ZERO,
    )
    .unwrap();
    let (assembled, caches) =
        endpoint_assembly(CHAT_MODEL, &format!("http://{}/v1", server.address));
    let router = from_assembled(assembled, caches).unwrap();
    let request = GenericRequest {
        call_type: "aresponses".to_owned(),
        args: arguments(args),
        logging: None,
        caller: None,
    };
    let GenericOutcome::Stream(stream) = router.generic.generic_call(request).await.unwrap() else {
        panic!("missing Responses stream")
    };
    (router, stream, server)
}

fn live_terminal(event: &str, usage: &str, space_left: Option<usize>) -> String {
    let mut payload =
        format!(r#"{{"type":"{event}","response":{{"id":"r1","usage":{usage},"padding":""#);
    let end = r#""}}"#;
    if let Some(remaining) = space_left {
        let target = ApiLimits::default()
            .max_event_bytes
            .checked_sub(remaining)
            .unwrap();
        let space = target
            .checked_sub(payload.len())
            .unwrap()
            .checked_sub(end.len())
            .unwrap();
        payload.push_str(&"x".repeat(space));
    }
    payload.push_str(end);
    payload
}

fn estimate_growth() -> usize {
    let usage: ResponseApiUsage =
        serde_json::from_str(r#"{"input_tokens":8,"output_tokens":1,"total_tokens":9}"#).unwrap();
    serde_json::to_vec(&usage)
        .unwrap()
        .len()
        .checked_sub("null".len())
        .unwrap()
}

fn assert_billed_event(chunk: &[u8], event: &str, counts: Option<[i64; 3]>) {
    let terminal: Json = serde_json::from_slice(chunk).unwrap();
    assert_eq!(
        object_field(&terminal, "type"),
        Some(&Json::Text(event.to_owned()))
    );
    let response = object_field(&terminal, "response").unwrap();
    let billed = object_field(response, "usage").unwrap();
    let Some([input, output, total]) = counts else {
        assert_eq!(billed, &Json::Null);
        return;
    };
    assert_eq!(
        object_field(billed, "input_tokens"),
        Some(&Json::Number(Number::from(input)))
    );
    assert_eq!(
        object_field(billed, "output_tokens"),
        Some(&Json::Number(Number::from(output)))
    );
    assert_eq!(
        object_field(billed, "total_tokens"),
        Some(&Json::Number(Number::from(total)))
    );
}

const TEXT_INPUT: &str = r#""hello""#;
const IMAGE_INPUT: &str = r#"[{"role":"user","content":[{"type":"input_text","text":"hello"},{"type":"input_image","image_url":"https://example.invalid/photo.png","detail":"low"}]}]"#;
const FILE_ID: &str = r#"[{"role":"user","content":[{"type":"input_text","text":"hello"},{"type":"input_image","image_url":"https://example.invalid/photo.png","detail":"low"},{"type":"input_file","file_id":"file-doc"}]}]"#;
const FILE_DATA: &str = r#"[{"role":"user","content":[{"type":"input_file","filename":"cat","file_data":"data:application/pdf;base64,JVBERg=="}]}]"#;
const IMAGE_ID: &str =
    r#"[{"role":"user","content":[{"type":"input_image","file_id":"file-photo","detail":"low"}]}]"#;
const REMOTE_IMAGE: &str = r#"[{"role":"user","content":[{"type":"input_image","image_url":"https://example.invalid/photo.png","detail":"high"}]}]"#;

#[rstest]
#[case::image("response.completed", "null", Some([93, 1, 94]), None, IMAGE_INPUT)]
#[case::mixed("response.completed", "null", Some([93, 1, 94]), None, FILE_ID)]
#[case::document("response.completed", "null", Some([93, 1, 94]), None, FILE_DATA)]
#[case::missing_url("response.completed", "null", None, None, IMAGE_ID)]
#[case::remote("response.completed", "null", Some([1452, 1, 1453]), None, REMOTE_IMAGE)]
#[case::complete("response.completed", "null", Some([8, 1, 9]), None, TEXT_INPUT)]
#[case::partial("response.incomplete", "null", Some([8, 1, 9]), None, TEXT_INPUT)]
#[case::exact_billed("response.completed", "null", Some([8, 1, 9]), Some(estimate_growth()), TEXT_INPUT)]
#[case::large_complete("response.completed", "null", Some([8, 1, 9]), Some(32), TEXT_INPUT)]
#[case::large_partial("response.incomplete", "null", Some([8, 1, 9]), Some(32), TEXT_INPUT)]
#[case::reported(
    "response.completed",
    r#"{"input_tokens":2,"output_tokens":5,"total_tokens":7}"#,
    Some([2, 5, 7]),
    Some(32),
    TEXT_INPUT
)]
#[tokio::test]
async fn endpoint_response_usage(
    #[case] event: &str,
    #[case] usage: &str,
    #[case] counts: Option<[i64; 3]>,
    #[case] space_left: Option<usize>,
    #[case] input: &str,
) {
    let delta = r#"{"type":"response.output_text.delta","delta":"Hi"}"#;
    let payload = live_terminal(event, usage, space_left);
    let body = format!("data: {delta}\n\ndata: {payload}\n\n");
    let (router, mut stream, server) = endpoint_response_stream(
        "text/event-stream",
        &body,
        &format!(r#"{{"model":"g","input":{input},"stream":true}}"#),
    )
    .await;
    assert_eq!(
        stream.next_chunk().await.unwrap().unwrap(),
        delta.as_bytes()
    );
    assert_eq!(router.caches.counters.successes_for_minute("first"), 0);
    let chunk = stream.next_chunk().await.unwrap().unwrap();
    assert_billed_event(&chunk, event, counts);
    assert_eq!(stream.chunks(), None);
    assert_eq!(router.caches.counters.successes_for_minute("first"), 1);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    stream.close().await;
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .starts_with("POST /v1/responses ")
    );
    assert_endpoint_attempt(&router, CHAT_MODEL, false, AttemptLeg::Async).await;
    assert_eq!(
        router
            .caches
            .counters
            .read(&endpoint_keys(CHAT_MODEL).tpm)
            .unwrap_or_default(),
        counts.map_or(0, |[_, _, total]| total)
    );
}

#[rstest]
#[case::below(-1)]
#[case::exact(0)]
#[case::above(1)]
#[tokio::test]
async fn endpoint_synthetic_boundary(#[case] offset: isize) {
    let size = ApiLimits::default()
        .max_event_bytes
        .checked_add_signed(offset)
        .unwrap();
    let mut bytes =
        br#"{"type":"response.completed","response":{"usage":{"total_tokens":12}}}"#.to_vec();
    bytes.resize(size, b' ');
    let event: Json = serde_json::from_slice(&bytes).unwrap();
    let mut relay = Relay::synthetic(vec![bytes.clone()]).unwrap();
    assert_eq!(relay.chunks(), None);
    assert_eq!(relay.next_chunk().await.unwrap(), Some(bytes));
    assert_eq!(relay.chunks(), (offset > 0).then(|| vec![event]));
    assert_eq!(relay.chunks(), None);
    assert_eq!(relay.next_chunk().await.unwrap(), None);
}

#[rstest]
#[case::missing(false, None)]
#[case::large_missing(true, None)]
#[case::large_reported(true, Some(123))]
#[tokio::test]
async fn endpoint_synthetic_usage(#[case] large: bool, #[case] total: Option<i64>) {
    let mut response = mock_responses_api_response(Some("Hi")).unwrap();
    if total.is_none() {
        response.usage = None;
    }
    if large {
        response.instructions = Some("x".repeat(ApiLimits::default().max_event_bytes));
    }
    let (router, mut stream, server) = endpoint_response_stream(
        "application/json",
        &serde_json::to_string(&response).unwrap(),
        r#"{"model":"g","input":"hello","_websearch_interception_converted_stream":true}"#,
    )
    .await;
    let terminal = last_response_event(&router, stream.as_mut()).await;
    assert_synthetic_usage(&terminal, response.instructions, total);
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .starts_with("POST /v1/responses ")
    );
    assert_endpoint_attempt(&router, CHAT_MODEL, false, AttemptLeg::Async).await;
    assert_eq!(
        router
            .caches
            .counters
            .read(&endpoint_keys(CHAT_MODEL).tpm)
            .unwrap_or_default(),
        total.unwrap_or_default()
    );
}

fn assert_synthetic_usage(terminal: &Json, instructions: Option<String>, total: Option<i64>) {
    let result = object_field(terminal, "response").unwrap();
    if let Some(text) = instructions {
        assert_eq!(
            object_field(result, "instructions"),
            Some(&Json::Text(text))
        );
    }
    match object_field(result, "usage") {
        None | Some(Json::Null) => assert_eq!(total, None),
        Some(usage) => assert_eq!(
            object_field(usage, "total_tokens"),
            Some(&Json::Number(Number::from(total.unwrap())))
        ),
    }
}

async fn last_response_event(router: &NativeRouter, stream: &mut dyn GenericStream) -> Json {
    while let Some(bytes) = stream.next_chunk().await.unwrap() {
        let event: Json = serde_json::from_slice(&bytes).unwrap();
        let counters = &router.caches.counters;
        assert_eq!(stream.chunks(), None);
        if object_field(&event, "type") == Some(&Json::Text("response.completed".to_owned())) {
            assert_eq!(counters.successes_for_minute("first"), 1);
            assert_eq!(stream.next_chunk().await.unwrap(), None);
            return event;
        }
        assert_eq!(counters.successes_for_minute("first"), 0);
        assert_eq!(counters.failures_for_minute("first"), 0);
        assert_eq!(counters.read(&endpoint_keys(CHAT_MODEL).rpm), None);
    }
    panic!("missing synthetic response.completed")
}

#[rstest]
#[case::full("azure/gpt-4o", false, CHAT_BODY, Some(12))]
#[case::stream("azure/gpt-4o", true, RELAY_STREAM, Some(12))]
#[case::unprojected("hosted_vllm/meta-llama/Llama-3-8B", false, CHAT_BODY, None)]
#[tokio::test]
async fn endpoint_azure_usage(
    #[case] model: &str,
    #[case] streaming: bool,
    #[case] body: &str,
    #[case] tokens: Option<i64>,
) {
    let server = serve(
        reply("200 OK", &[("x-test", "relay")], body),
        Duration::ZERO,
    )
    .unwrap();
    let (assembled, caches) = endpoint_assembly(model, &format!("http://{}", server.address));
    let router = from_assembled(assembled, caches).unwrap();
    let stream = if streaming { r#","stream":true"# } else { "" };
    let args = arguments(&format!(
        r#"{{"model":"g","method":"POST","endpoint":"/chat/completions","api_version":"2024-02-01","json":{{"messages":[{{"role":"user","content":"Hello"}}]{stream}}}}}"#
    ));
    let request = GenericRequest {
        call_type: ALLM_PASSTHROUGH_ROUTE.to_owned(),
        args,
        logging: None,
        caller: None,
    };
    let GenericOutcome::Http(response) = router.generic.generic_call(request).await.unwrap() else {
        panic!("HTTP response")
    };
    assert_eq!(response.status, 200);
    assert!(
        response
            .headers
            .iter()
            .any(|(key, value)| key.eq_ignore_ascii_case("x-test") && value == "relay")
    );
    assert_relay_body(&router, model, response.body, streaming, body).await;
    server.finish().unwrap();
    let counters = &router.caches.counters;
    assert_eq!(counters.read(&endpoint_keys(model).tpm), tokens);
    if tokens.is_some() {
        assert_endpoint_attempt(&router, model, false, AttemptLeg::Async).await;
    } else {
        assert_eq!(counters.successes_for_minute("first"), 0);
        assert_eq!(counters.failures_for_minute("first"), 0);
        assert_eq!(counters.read(&endpoint_keys(model).rpm), None);
    }
}

async fn assert_relay_body(
    router: &NativeRouter,
    model: &str,
    reply: PassthroughBody,
    streaming: bool,
    body: &str,
) {
    match reply {
        PassthroughBody::Full(bytes) => {
            assert!(!streaming);
            assert_eq!(bytes.to_vec(), body.as_bytes());
        }
        PassthroughBody::Stream(mut relay) => {
            assert!(streaming);
            let mut observed = Vec::new();
            while let Some(bytes) = relay.next_chunk().await.unwrap() {
                assert_eq!(router.caches.counters.successes_for_minute("first"), 0);
                assert_eq!(router.caches.counters.read(&endpoint_keys(model).rpm), None);
                observed.extend(bytes);
            }
            relay.background_tasks.close();
            relay.background_tasks.wait().await;
            assert_eq!(observed, body.as_bytes());
        }
    }
}

#[tokio::test]
async fn endpoint_relay_projection() {
    use super::provider::relay::projection::handler;
    use betterlite_logging::logging_success::types::{SuccessMode, SuccessResult};

    let (assembled, caches) = endpoint_assembly(CHAT_MODEL, "http://localhost/v1");
    let services = &assembled.endpoints;
    let observer = handler(
        &caches,
        &services.source,
        &services.parts.completion.parts.clock,
    );
    let state = assembled
        .session
        .logging(CHAT_MODEL, ALLM_PASSTHROUGH_ROUTE, Some(true))
        .unwrap();
    let body: Json = serde_json::from_str(CHAT_BODY).unwrap();
    let result = SuccessResult::Chat(body.clone());
    assert_eq!(
        observer
            .stream_assembler
            .assemble(&state, &result, SuccessMode::Async),
        Some(body.clone())
    );
    assert!(
        observer
            .payload_builder
            .build(&state, &body, state.start_time, EndpointClock.now())
            .is_none()
    );
}

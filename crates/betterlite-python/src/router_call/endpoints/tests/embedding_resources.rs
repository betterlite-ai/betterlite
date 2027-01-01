use super::provider::{
    Calls,
    media::{client::moderation_delay, model_free},
};
use crate::embeddings::{convert::EmbeddingArguments, request::build as embedding_request};
use crate::responses::session::SessionState;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::{
    multipart::{MultipartPart, encode},
    outbound::{OutboundRequest, RequestBody},
    transport_error::TransportError,
};
use betterlite_http_fixture::server::serve_each;
use betterlite_openai::moderation_request::ModerationRequest;
use betterlite_openai::workload_identity::error::WorkloadIdentityError as IdentityError;
use betterlite_openai::workload_identity::transport::WorkloadIdentityTransport;
use betterlite_sdk::completion_call::ports::Sleeper;
use http::HeaderMap;
use jiff::Timestamp;
use rand::{RngExt as _, SeedableRng as _, rngs::StdRng};
use std::{fs, io::ErrorKind, net::TcpListener, sync::Mutex};
use tempfile::tempdir;

fn moderation_executor(
    address: SocketAddr,
    settings: &[(&str, &str)],
) -> Arc<dyn GenericCallExecutor> {
    let mut env = BTreeMap::from([
        ("OPENAI_BASE_URL".to_owned(), format!("http://{address}/v1")),
        ("OPENAI_API_KEY".to_owned(), "sk-test".to_owned()),
    ]);
    env.extend(
        settings
            .iter()
            .map(|&(key, value)| (key.to_owned(), value.to_owned())),
    );
    let client = outbound_client(&env).unwrap();
    let tools = NativeToolCalls::new().unwrap();
    let costs = (SettingsWire::default(), Arc::default());
    let mut ports =
        provider::entries(&client, Arc::new(EndpointClock), env, tools.cache, costs).unwrap();
    super::destination::guard(&mut ports.entries, [], &FallbackSettings::default());
    let executors = GenericExecutors::new(ports.entries).unwrap();
    executors.executor("moderation").unwrap()
}

fn send_moderation(
    address: SocketAddr,
    settings: &[(&str, &str)],
) -> Result<GenericOutcome, GenericError> {
    let executor = moderation_executor(address, settings);
    let request = GenericRequest {
        call_type: "moderation".to_owned(),
        args: arguments(r#"{"input":"hi","timeout":2,"organization":"ignored"}"#),
        logging: None,
        caller: None,
    };
    get_runtime().block_on(executor.call(request))
}

fn model_free_call(
    replies: Vec<Vec<u8>>,
    settings: &[(&str, &str)],
) -> (Result<GenericOutcome, GenericError>, Vec<SentRequest>) {
    let server = serve_each(replies).unwrap();
    let answer = send_moderation(server.address, settings);
    let requests = server.finish().unwrap();
    for (count, sent) in requests.iter().enumerate() {
        assert!(sent.line.starts_with("POST /v1/moderations "));
        assert!(sent.head.contains("Bearer sk-test"));
        assert!(
            sent.head
                .contains(&format!("x-stainless-retry-count: {count}"))
        );
        assert_eq!(arguments(&sent.body), arguments(r#"{"input":"hi"}"#));
    }
    (answer, requests)
}

#[test]
fn endpoint_model_free_moderation() {
    let headers = [("content-type", "application/json")];
    let (result, requests) = model_free_call(vec![reply("200 OK", &headers, MODERATION)], &[]);
    let [sent] = requests.as_slice() else {
        panic!("expected one request")
    };
    assert!(!sent.head.contains("openai-organization:"));
    assert!(!sent.head.contains("openai-project:"));
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected a moderation response");
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("missing moderation metadata");
    };
    assert_eq!(hidden.get("litellm_model_name"), Some(&Json::Null));
    assert_eq!(
        hidden.get("additional_headers"),
        Some(&Json::Object(RequestMap::new()))
    );
}

#[test]
fn endpoint_embedding_plain_dispatch_hidden_params() {
    let args = arguments(
        r#"{"model":"openai/small","input":"hi","model_info":{"id":"east"},"dimensions":2,"allowed_openai_params":["dimensions"],"extra_query":{"foo":"bar"}}"#,
    );
    let (result, line, _head, body) = call_server("aembedding", args, EMBEDDING);
    assert!(line.starts_with("POST /v1/embeddings "), "{line}");
    assert!(body.contains("hi"), "{body}");
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected an embedding object")
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params")
    };
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
    assert_eq!(
        hidden.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
    let data = arguments(&body);
    assert_eq!(
        data.get("dimensions"),
        Some(&serde_json::from_str::<Json>("2").unwrap())
    );
    assert_eq!(
        data.get("extra_query"),
        Some(&Json::Object(arguments(r#"{"foo":"bar"}"#)))
    );
}
#[test]
fn endpoint_embedding_resource_failure() {
    let args = r#"{"model":"openai/small","input":"hi","extra_headers":{"x-test":"a"}}"#;
    let (result, line, body) = resource(
        "aembedding",
        args,
        r#"{"error":{"message":"denied","type":"authentication_error","code":"invalid_api_key"}}"#,
        "401 Unauthorized",
    );
    assert!(line.starts_with("POST /v1/embeddings "), "{line}");
    assert!(body.contains("hi"), "{body}");
    let Err(error) = result else {
        panic!("expected an embedding failure")
    };
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.status_code, Some(401));
}
#[rstest]
#[case::default(
    "aembedding",
    r#"{"model":"openai/text-embedding-3-small","input":"hi","mock_response":[0.2]}"#,
    "https://api.openai.com"
)]
#[case::blocking(
    "embedding",
    r#"{"model":"openai/text-embedding-3-small","input":"hi","mock_response":[0.2]}"#,
    "https://api.openai.com"
)]
#[case::alias("aembedding", r#"{"model":"openai/text-embedding-3-small","input":"hi","mock_response":[0.2],"base_url":"https://embedding.example/v1"}"#, "https://embedding.example/v1")]
#[case::gemini(
    "embedding",
    r#"{"model":"gemini/gemini-embedding-001","input":"hi","mock_response":[0.2]}"#,
    "https://generativelanguage.googleapis.com/v1beta/models/gemini-embedding-001:generateContent"
)]
fn endpoint_embedding_mock_base(#[case] name: &str, #[case] args: &str, #[case] expected: &str) {
    let mut request = arguments(args);
    let model = request.get("model").cloned().unwrap();
    request.insert(
        "model_info".to_owned(),
        Json::Object(arguments(r#"{"id":"east"}"#)),
    );
    let GenericOutcome::Json(Json::Object(fields)) = dispatch(name, request).unwrap() else {
        panic!("expected an embedding object");
    };
    let data: Json =
        serde_json::from_str(r#"[{"object":"embedding","index":0,"embedding":[0.2]}]"#).unwrap();
    assert_eq!(fields.get("data"), Some(&data));
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params");
    };
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text(expected.to_owned()))
    );
    assert_eq!(hidden.get("litellm_model_name"), Some(&model));
    assert_eq!(hidden.get("model_id"), Some(&Json::Text("east".to_owned())));
    assert!(matches!(hidden.get("litellm_call_id"), Some(Json::Text(id)) if !id.is_empty()));
    if name == "aembedding" {
        assert_eq!(
            hidden.get("custom_llm_provider"),
            Some(&Json::Text("openai".to_owned()))
        );
        assert_eq!(
            hidden.get("response_cost").cloned().unwrap(),
            serde_json::from_str::<Json>("2e-7").unwrap()
        );
    }
}
#[rstest]
#[case::dimensions(r#"{"dimensions":8,"encoding_format":"float"}"#, Some(8))]
#[case::dropped(r#"{"dimensions":8,"additional_drop_params":["dimensions"]}"#, None)]
#[case::dropped_encoding(r#"{"encoding_format":"base64","drop_params":true}"#, None)]
fn endpoint_vertex_embed_params(
    #[case] args: &str,
    #[case] dimensions: Option<u32>,
    #[values("gemini", "vertex_ai")] provider: &str,
) {
    let arguments: EmbeddingArguments = serde_json::from_str(args).unwrap();
    let request = embedding_request(
        &arguments,
        "gemini-embedding-001",
        provider,
        false,
        &BTreeMap::new(),
    )
    .unwrap();
    assert_eq!(request.dimensions, dimensions);
    assert_eq!(request.encoding_format, None);
}
#[rstest]
#[case::user(
    r#"{"model":"gemini/gemini-embedding-001","input":"hi","mock_response":[0.2],"user":"caller"}"#,
    "user"
)]
#[case::base64(r#"{"model":"gemini/gemini-embedding-001","input":"hi","mock_response":[0.2],"encoding_format":"base64"}"#, "encoding_format")]
fn endpoint_gemini_bad_params(#[case] args: &str, #[case] field: &str) {
    let error = failure("embedding", arguments(args));
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "UnsupportedParamsError");
    assert!(payload.message.contains(field), "{}", payload.message);
}

const GEMINI_REPLY: &str = r#"{"embeddings":[{"values":[0.1,0.2]}]}"#;
const CHOSEN_MULTIPART: &str = "multipart/form-data; boundary=chosen";

#[rstest]
#[case::count("headers", 257, 1, "256 header fields")]
#[case::bytes("extra_headers", 1, 0xFFFF, "64 KiB")]
fn endpoint_gemini_headers(
    #[case] key: &str,
    #[case] count: usize,
    #[case] length: usize,
    #[case] limit: &str,
) {
    let mut args = arguments(r#"{"model":"gemini/gemini-embedding-001","input":"hi"}"#);
    let nested = (0..count)
        .map(|index| (format!("x-nested-{index}"), Json::Text("x".repeat(length))))
        .collect();
    let body = RequestMap::from([(key.to_owned(), Json::Object(nested))]);
    let mut invalid = args.clone();
    invalid.extend(body.clone());
    assert!(failure("aembedding", invalid).to_string().contains(limit));

    args.insert("extra_body".to_owned(), Json::Object(body));
    let (result, line, head, sent) = call_server("aembedding", args, GEMINI_REPLY);
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
    assert!(line.contains(":batchEmbedContents"));
    assert!(!head.contains("x-nested-"));
    assert!(!sent.contains("x-nested-"));
}

#[test]
fn endpoint_gemini_header_merge() {
    let args = arguments(
        r#"{"model":"gemini/gemini-embedding-001","input":"hi","headers":{"x-kept":"yes","x-scope":"base"},"extra_headers":{"x-scope":"extra"},"extra_body":{"extra_headers":{"x-kept":"nested"}}}"#,
    );
    let (result, _line, head, _body) = call_server("embedding", args, GEMINI_REPLY);
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
    assert!(head.contains("x-kept: yes"));
    assert!(head.contains("x-scope: extra"));
    assert!(!head.contains("x-kept: nested"));
}

#[test]
fn endpoint_embedding_resource_hidden_params() {
    let args = arguments(
        r#"{"model":"openai/small","input":"hi","extra_headers":{"x-test":"a"},"dimensions":2,"allowed_openai_params":["dimensions"]}"#,
    );
    let (result, line, head, body) = call_server("aembedding", args, EMBEDDING);
    assert!(line.starts_with("POST /v1/embeddings "), "{line}");
    assert!(head.contains("x-test: a"), "{head}");
    assert!(body.contains("hi"), "{body}");
    assert_eq!(
        arguments(&body).get("dimensions"),
        Some(&serde_json::from_str::<Json>("2").unwrap())
    );
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected an embedding object")
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("expected hidden params")
    };
    assert_eq!(
        hidden.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
}

#[test]
fn endpoint_model_free_error() {
    let body = r#"{"error":{"message":"rejected","type":"bad_input","param":"input"}}"#;
    let (result, requests) = model_free_call(
        vec![reply(
            "400 Bad Request",
            &[("content-type", "application/json")],
            body,
        )],
        &[],
    );
    assert_eq!(requests.len(), 1);
    let Err(error) = result else {
        panic!("expected a rejection")
    };
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    assert_eq!(payload.status_code, Some(400));
    assert_eq!(payload.sdk_body.unwrap().param.as_deref(), Some("input"));
}

#[test]
fn endpoint_model_free_retry() {
    let headers = [("content-type", "application/json")];
    let (answer, requests) = model_free_call(
        vec![
            reply("429 Too Many Requests", &headers, "{}"),
            reply("500 Internal Server Error", &headers, "{}"),
            reply("200 OK", &headers, MODERATION),
        ],
        &[
            ("OPENAI_ORG_ID", "org-router"),
            ("OPENAI_PROJECT_ID", "proj-local"),
        ],
    );
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|sent| sent.head.contains("openai-organization: org-router"))
    );
    assert!(
        requests
            .iter()
            .all(|sent| sent.head.contains("openai-project: proj-local"))
    );
    assert!(matches!(
        answer.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

#[rstest]
#[case::disabled("429 Too Many Requests", "true", "0", 1)]
#[case::veto("500 Server Error", "false", "3", 1)]
#[case::force("400 Bad Request", "true", "1", 2)]
#[case::empty("408 Request Timeout", "", "", 3)]
#[case::unrecognized("409 Conflict", "False", "3", 4)]
#[case::permanent("499 Error", "unknown", "3", 1)]
#[case::redirect_force("300 Multiple Choices", "true", "1", 2)]
#[case::redirect_veto("300 Multiple Choices", "false", "1", 1)]
fn endpoint_model_free_limits(
    #[case] status: &str,
    #[case] directive: &str,
    #[case] retries: &str,
    #[case] attempts: usize,
) {
    let headers = [
        ("Content-Type", "application/json"),
        ("X-Should-Retry", directive),
        ("Retry-After-Ms", "1"),
        ("Retry-After", "121"),
    ];
    let settings = [
        ("OPENAI_ORG_ID", ""),
        ("OPENAI_PROJECT_ID", ""),
        ("DEFAULT_MAX_RETRIES", retries),
    ];
    let body =
        r#"{"error":{"message":"denied","type":"bad_input","param":"input","code":"denied"}}"#;
    let (answer, requests) =
        model_free_call(vec![reply(status, &headers, body); attempts], &settings);
    assert_eq!(requests.len(), attempts);
    assert!(
        requests
            .iter()
            .all(|sent| !sent.head.contains("openai-organization:"))
    );
    assert!(
        requests
            .iter()
            .all(|sent| !sent.head.contains("openai-project:"))
    );
    let Err(error) = answer else {
        panic!("expected the last rejection")
    };
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    let code = status.split_whitespace().next().unwrap();
    assert_eq!(payload.status_code, Some(code.parse::<u16>().unwrap()));
    assert_eq!(payload.sdk_body.unwrap().param.as_deref(), Some("input"));
}

#[test]
fn endpoint_model_free_delay_cap() {
    let headers = [("retry-after", "121"), ("x-should-retry", "true")];
    let (answer, requests) =
        model_free_call(vec![reply("429 Too Many Requests", &headers, "{}")], &[]);
    assert_eq!(requests.len(), 1);
    let Err(error) = answer else {
        panic!("expected a rate limit error")
    };
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    assert_eq!(payload.status_code, Some(429));
}

#[rstest]
#[case::seconds("1.125", "invalid", Some(1_125_000))]
#[case::milliseconds("121", "12.5", Some(12_500))]
#[case::date("Thu, 01 Jan 1970 00:01:00 GMT", "", Some(59_750_000))]
#[case::limit("120", "", Some(120_000_000))]
#[case::past_limit("120.001", "", None)]
fn endpoint_model_free_wait(
    #[case] seconds: &str,
    #[case] milliseconds: &str,
    #[case] expected: Option<u128>,
) {
    let rng = Mutex::new(StdRng::seed_from_u64(0_u64));
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", seconds.parse().unwrap());
    headers.insert("retry-after-ms", milliseconds.parse().unwrap());
    let result = Ok(UpstreamResponse {
        status: 429,
        headers,
        body: Vec::new(),
    });
    let now = Timestamp::from_millisecond(250).unwrap();
    let delay = moderation_delay(&result, Duration::ZERO, now, &rng);
    assert_eq!(delay.map(|wait| wait.as_micros()), expected);
}

#[rstest]
#[case::malformed("invalid")]
#[case::zero("0")]
#[case::negative("-1")]
#[case::nonfinite("inf")]
fn endpoint_model_free_backoff(#[case] seconds: &str) {
    let rng = Mutex::new(StdRng::seed_from_u64(0_u64));
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", seconds.parse().unwrap());
    let result = Ok(UpstreamResponse {
        status: 500,
        headers,
        body: Vec::new(),
    });
    let delay = moderation_delay(&result, Duration::from_secs(8), Timestamp::UNIX_EPOCH, &rng);
    assert!((Duration::from_secs(6)..Duration::from_secs(8)).contains(&delay.unwrap()));
}

#[test]
fn endpoint_model_free_transport() {
    let rng = Mutex::new(StdRng::seed_from_u64(0_u64));
    let now = Timestamp::UNIX_EPOCH;
    let wait = Duration::from_millis(500);
    let request = outbound_client(&BTreeMap::new())
        .unwrap()
        .client
        .get("://")
        .build()
        .unwrap_err();
    let failed = Err(IdentityError::Transport(TransportError::Connect(request)));
    let delay = moderation_delay(&failed, wait, now, &rng);
    assert!((Duration::from_millis(375)..wait).contains(&delay.unwrap()));
    let too_large = Err(IdentityError::Transport(TransportError::BodyTooLarge {
        limit: 1,
    }));
    assert_eq!(moderation_delay(&too_large, wait, now, &rng), None);
    let mut headers = HeaderMap::new();
    headers.insert("x-should-retry", "true".parse().unwrap());
    let success = Ok(UpstreamResponse {
        status: 299,
        headers,
        body: Vec::new(),
    });
    assert_eq!(moderation_delay(&success, wait, now, &rng), None);
}

#[test]
fn endpoint_negative_retries() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let setting = "DEFAULT_MAX_RETRIES";
    let answer = send_moderation(listener.local_addr().unwrap(), &[(setting, "-1")]);
    let Err(error) = answer else {
        panic!("negative retry budget accepted")
    };
    assert!(error.to_string().contains(setting));
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[rstest]
#[case::redirect("300 Multiple Choices", "true", None)]
#[case::conflict("429 Rate Limited", "false", Some("true"))]
#[case::repeated("429 Rate Limited", "false", Some("false"))]
fn endpoint_moderation_retry_hint(
    #[case] status: &str,
    #[case] first: &str,
    #[case] second: Option<&str>,
) {
    let mut headers = vec![("X-Should-Retry", first), ("retry-after-ms", "1")];
    if let Some(value) = second {
        headers.push(("x-should-retry", value));
    }
    let replies = vec![
        reply(status, &headers, "{}"),
        reply("200 OK", &[], MODERATION),
    ];
    let (answer, requests) = model_free_call(replies, &[]);
    assert_eq!(requests.len(), 2);
    assert!(matches!(
        answer.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
}

struct RetryWaits(Mutex<Vec<Duration>>);

#[async_trait]
impl Sleeper for RetryWaits {
    async fn sleep(&self, duration: Duration) {
        self.0.lock().unwrap().push(duration);
    }
}

fn retry_schedule_replies() -> Vec<Vec<u8>> {
    let repeated = [("retry-after", "121"), ("retry-after", "1")];
    let mut replies = vec![reply("500 Server Error", &repeated, "{}"); 6];
    let headers = [
        ("retry-after-ms", "123000"),
        ("retry-after-ms", "3"),
        ("retry-after", "1.25"),
    ];
    replies.push(reply("429 Rate Limited", &headers, "{}"));
    let date = [("Retry-After", "Tue, 03 Mar 2026 06:13:47 GMT")];
    replies.push(reply("500 Server Error", &date, "{}"));
    replies.push(reply("200 OK", &[], MODERATION));
    replies
}

#[test]
fn endpoint_moderation_schedule() {
    let replies = retry_schedule_replies();
    let server = serve_each(replies).unwrap();
    let config = r#"{"environment":{"OPENAI_API_KEY":"sk-test","DEFAULT_MAX_RETRIES":"8"}}"#;
    let base = format!("http://{}/v1", server.address);
    let tools = NativeToolCalls::new().unwrap();
    let state = SessionState::build(config, tools.cache).unwrap();
    let deployment = TextSession::build(config)
        .unwrap()
        .moderation_deployment("omni-moderation-latest", None, Some(base))
        .unwrap();
    let request = ModerationRequest::parse(br#"{"input":"hi"}"#).unwrap();
    let waits = RetryWaits(Mutex::new(Vec::new()));
    let seed = 41_u64;
    *state.executor.random.lock().unwrap() = StdRng::seed_from_u64(seed);
    let mut random = StdRng::seed_from_u64(seed);
    let exchange = Arc::new(state.client.clone());
    let calls = Calls(
        Arc::new(state),
        Arc::new(EndpointClock),
        exchange,
        Mutex::default(),
    );
    let pending = model_free(&calls, &deployment, &request, &waits, None);
    get_runtime().block_on(pending).unwrap();
    assert_eq!(server.finish().unwrap().len(), 9);
    let mut expected = [500_u64, 1000, 2000, 4000, 8000, 8000]
        .map(|millis| {
            Duration::from_millis(millis).mul_f64(random.random::<f64>().mul_add(-0.25, 1.0))
        })
        .to_vec();
    expected.push(Duration::from_millis(1250));
    expected.push(Duration::from_secs(37));
    assert_eq!(waits.0.into_inner().unwrap(), expected);
}

#[test]
fn endpoint_moderation_refused() {
    let reserved = RefusedPort::bind().unwrap();
    let Err(error) = send_moderation(reserved.address, &[("DEFAULT_MAX_RETRIES", "0")]) else {
        panic!("expected a connection failure");
    };
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    assert_eq!(payload.kind, "APIConnectionError");
    assert_eq!(
        payload.message,
        format!("http://{}/v1/moderations", reserved.address)
    );
    assert!(payload.response_headers.is_none());
    assert!(payload.sdk_body.is_none());
}

#[test]
fn endpoint_moderation_headers() {
    let custom = " OpenAI-Project : overridden \nX-Trace: first\nX-Trace: a:b\nx-trace: second\nx-stainless-retry-count: 100";
    let settings = [
        ("OPENAI_PROJECT_ID", "proj-local"),
        ("OPENAI_ORG_ID", "org-router"),
        ("OPENAI_CUSTOM_HEADERS", custom),
    ];
    let replies = vec![
        reply("429 Rate Limited", &[("retry-after-ms", "1")], "{}"),
        reply("200 OK", &[], MODERATION),
    ];
    let (answer, requests) = model_free_call(replies, &settings);
    assert!(matches!(
        answer.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
    let [first, second] = requests.as_slice() else {
        panic!("expected two moderation attempts");
    };
    assert!(first.head.contains("x-stainless-retry-count: 0"));
    assert!(second.head.contains("x-stainless-retry-count: 1"));
    assert!(requests.iter().all(|sent| {
        sent.head.contains("openai-project: overridden")
            && sent.head.contains("openai-organization: org-router")
            && sent.head.contains("x-trace: a:b")
            && sent.head.contains("x-trace: second")
            && sent.head.matches("x-trace:").count() == 2
            && !sent.head.contains("proj-local")
            && !sent.head.contains("x-trace: first")
            && !sent.head.contains("x-stainless-retry-count: 100")
    }));
}

fn multipart_input(delimiter: &str, input: &str) -> String {
    format!(
        "--{delimiter}\r\nContent-Disposition: form-data; name=\"input\"\r\n\r\n{input}\r\n--{delimiter}--\r\n"
    )
}

#[rstest]
#[case::generated("multipart/form-data", None, "hi")]
#[case::mixed_case("multipart/form-data; Boundary=chosen", None, "hi")]
#[case::explicit(CHOSEN_MULTIPART, Some("chosen"), "a--chosenb")]
#[case::quoted(r#"multipart/form-data; boundary="Route-42""#, Some("Route-42"), "hi")]
#[case::whitespace(
    "multipart/form-data; boundary=chosen ; charset=UTF-8",
    Some("chosen"),
    "hi"
)]
fn endpoint_moderation_multipart(
    #[case] content_type: &str,
    #[case] expected: Option<&str>,
    #[case] input: &str,
) {
    let server = serve(reply("200 OK", &[], MODERATION), Duration::ZERO).unwrap();
    let custom = format!("Content-Type: {content_type}");
    let executor = moderation_executor(server.address, &[("OPENAI_CUSTOM_HEADERS", &custom)]);
    let value = serde_json::to_string(input).unwrap();
    let request = GenericRequest {
        call_type: "moderation".to_owned(),
        args: arguments(&format!(r#"{{"input":{value}}}"#)),
        logging: None,
        caller: None,
    };
    get_runtime().block_on(executor.call(request)).unwrap();
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/moderations "));
    assert_eq!(sent.head.matches("content-type:").count(), 1);
    let delimiter = if let Some(explicit) = expected {
        let header = format!("content-type: {content_type}");
        assert!(sent.head.lines().any(|line| line == header));
        explicit
    } else {
        let prefix = "content-type: multipart/form-data; boundary=";
        let mut lines = sent.head.lines();
        let boundary = lines.find_map(|line| line.strip_prefix(prefix)).unwrap();
        assert!(!boundary.is_empty());
        assert_ne!(boundary, "chosen");
        boundary
    };
    assert_eq!(sent.body, multipart_input(delimiter, input));
}

#[rstest]
#[case::at_end(b"--chosen")]
#[case::opening(b"first\r\n--chosen\r\nlast")]
#[case::padded_close(b"first\r\n--chosen-- \t\r\nlast")]
fn endpoint_multipart_delimiter(#[case] data: &[u8]) {
    let part = MultipartPart {
        name: "input".to_owned(),
        file_name: None,
        content_type: None,
        data: data.to_vec(),
    };
    let error = encode("chosen", &[part]).unwrap_err();
    assert!(
        matches!(error, TransportError::MultipartBoundary { boundary } if boundary == "chosen")
    );
}

#[test]
fn endpoint_moderation_redirect() {
    let headers = [
        ("Location", "/next"),
        ("Set-Cookie", "route=x; Path=/"),
        ("Set-Cookie", "scope=private; Path=/v1"),
        ("Set-Cookie", "expired=old; Max-Age=0; Path=/"),
        ("Set-Cookie", "secure=private; Secure; Path=/"),
    ];
    let server = serve_each(vec![
        reply("307 Temporary Redirect", &headers, ""),
        reply("200 OK", &[], MODERATION),
    ])
    .unwrap();
    let env = [
        ("DEFAULT_MAX_RETRIES", "0"),
        ("OPENAI_CUSTOM_HEADERS", "Cookie: caller=first"),
    ];
    send_moderation(server.address, &env).unwrap();
    let requests = server.finish().unwrap();
    let [first, redirected] = requests.as_slice() else {
        panic!("expected one redirect");
    };
    assert!(first.line.starts_with("POST /v1/moderations "));
    assert!(redirected.line.starts_with("POST /next "));
    assert_eq!(redirected.body, first.body);
    assert_eq!(arguments(&redirected.body), arguments(r#"{"input":"hi"}"#));
    assert!(redirected.head.contains("authorization: Bearer sk-test"));
    assert!(redirected.head.contains("x-stainless-retry-count: 0"));
    assert!(
        first
            .head
            .lines()
            .any(|line| line == "cookie: caller=first")
    );
    assert!(
        redirected
            .head
            .lines()
            .any(|line| line == "cookie: route=x")
    );
}

#[test]
fn endpoint_redirect_cookie_order() {
    let headers = [
        ("Location", "/v1/next"),
        ("Set-Cookie", "route=root; Path=/"),
        ("Set-Cookie", "route=specific; Path=/v1"),
        ("Set-Cookie", "a=later; Path=/v1"),
        ("Set-Cookie", "route=replaced; Path=/v1"),
    ];
    let server = serve_each(vec![
        reply("307 Temporary Redirect", &headers, ""),
        reply("200 OK", &[], MODERATION),
    ])
    .unwrap();
    send_moderation(server.address, &[("DEFAULT_MAX_RETRIES", "0")]).unwrap();
    let requests = server.finish().unwrap();
    let [_, redirected] = requests.as_slice() else {
        panic!("expected one redirect");
    };
    let cookie = "cookie: route=replaced; a=later; route=root";
    assert!(redirected.head.lines().any(|line| line == cookie));
}

#[test]
fn endpoint_redirect_isolated() {
    let headers = [("Location", "/next"), ("Set-Cookie", "route=x; Path=/")];
    let server = serve_each(vec![
        reply("307 Temporary Redirect", &headers, ""),
        reply("429 Rate Limited", &[("retry-after-ms", "1")], "{}"),
        reply("200 OK", &[], MODERATION),
    ])
    .unwrap();
    send_moderation(server.address, &[("DEFAULT_MAX_RETRIES", "1")]).unwrap();
    let requests = server.finish().unwrap();
    let [first, redirected, retry] = requests.as_slice() else {
        panic!("expected a redirect and an ordinary retry");
    };
    assert!(!first.head.contains("cookie:"));
    assert!(
        redirected
            .head
            .lines()
            .any(|line| line == "cookie: route=x")
    );
    assert!(!retry.head.contains("cookie:"));
}

#[rstest]
#[case::json(None, r#"{"input":"hi"}"#.to_owned())]
#[case::multipart(Some(CHOSEN_MULTIPART), multipart_input("chosen", "hi"))]
fn endpoint_redirect_credentials(#[case] kind: Option<&str>, #[case] body: String) {
    let remote_headers = [("Location", "/final"), ("Set-Cookie", "remote=y; Path=/")];
    let target = serve_each(vec![
        reply("307 Temporary Redirect", &remote_headers, ""),
        reply("200 OK", &[], MODERATION),
    ])
    .unwrap();
    let location = format!("http://{}/next", target.address);
    let headers = [
        ("Location", location.as_str()),
        ("Set-Cookie", "route=x; Path=/"),
    ];
    let redirect = reply("307 Temporary Redirect", &headers, "");
    let source = serve(redirect, Duration::ZERO).unwrap();
    let extra = kind.map_or_else(String::new, |value| format!("\nContent-Type: {value}"));
    let custom = format!("X-Secret: only-first{extra}");
    send_moderation(source.address, &[("OPENAI_CUSTOM_HEADERS", &custom)]).unwrap();
    let original = source.finish().unwrap();
    let hops = target.finish().unwrap();
    let [forwarded, final_hop] = hops.as_slice() else {
        panic!("expected two requests to the new origin");
    };
    assert!(original.head.contains("only-first"));
    assert!(forwarded.line.starts_with("POST /next "));
    assert!(forwarded.head.contains("accept: application/json"));
    let content_type = format!("content-type: {}", kind.unwrap_or("application/json"));
    assert!(forwarded.head.lines().any(|line| line == content_type));
    assert_eq!(forwarded.body, original.body);
    assert_eq!(forwarded.body, body);
    assert!(!forwarded.head.contains("authorization:"));
    assert!(!forwarded.head.contains("cookie:"));
    assert!(!forwarded.head.contains("only-first"));
    assert!(
        final_hop
            .head
            .lines()
            .any(|line| line == "cookie: remote=y")
    );
}

#[test]
fn endpoint_redirect_loop() {
    let hop = reply("307 Temporary Redirect", &[("Location", "/again")], "");
    let server = serve_each(vec![hop; 22]).unwrap();
    let Err(error) = send_moderation(server.address, &[("DEFAULT_MAX_RETRIES", "1")]) else {
        panic!("expected redirect exhaustion");
    };
    let url = format!("http://{}/v1/moderations", server.address);
    let requests = server.finish().unwrap();
    assert_eq!(requests.len(), 22);
    let (first, retry) = requests.split_at(11);
    assert!(
        first
            .iter()
            .all(|sent| sent.head.contains("x-stainless-retry-count: 0"))
    );
    assert!(
        retry
            .iter()
            .all(|sent| sent.head.contains("x-stainless-retry-count: 1"))
    );
    assert!(
        retry
            .first()
            .unwrap()
            .line
            .starts_with("POST /v1/moderations ")
    );
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    assert_eq!(payload.kind, "APIConnectionError");
    assert_eq!(payload.message, url);
    assert!(payload.response_headers.is_none());
    assert!(payload.sdk_body.is_none());
}

#[test]
fn endpoint_moderation_order() {
    let settings = [
        ("OPENAI_PROJECT_ID", "proj-local"),
        ("OPENAI_ORG_ID", "org-local"),
        (
            "OPENAI_CUSTOM_HEADERS",
            "openai-project: alternate\nopenai-organization: other",
        ),
    ];
    let replies = vec![
        reply("429 Rate Limited", &[("retry-after-ms", "1")], "{}"),
        reply("200 OK", &[], MODERATION),
    ];
    let (result, requests) = model_free_call(replies, &settings);
    result.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|sent| {
        let values = |prefix: &str| {
            sent.head
                .lines()
                .filter_map(|line| line.strip_prefix(prefix))
                .collect::<Vec<_>>()
        };
        values("openai-project: ") == ["alternate", "proj-local"]
            && values("openai-organization: ") == ["other", "org-local"]
    }));
}

#[rstest]
#[case::name("bad name: secret".to_owned())]
#[case::value("x-name: secret\rforged".to_owned())]
#[case::size(format!("x:{}", " ".repeat(TransportLimits::DEFAULT.header_bytes.saturating_sub(1))))]
#[case::count("x-name: value\n".repeat(257))]
fn endpoint_bad_custom_headers(#[case] custom: String) {
    let port = RefusedPort::bind().unwrap();
    let setting = "OPENAI_CUSTOM_HEADERS";
    let Err(error) = send_moderation(port.address, &[(setting, &custom)]) else {
        panic!("invalid custom headers accepted");
    };
    assert!(error.to_string().contains(setting));
    assert!(!error.to_string().contains("secret"));
}

#[test]
fn endpoint_custom_header_limits() {
    let mut custom = "x: a\n".repeat(256);
    let remaining = TransportLimits::DEFAULT
        .header_bytes
        .checked_sub(custom.len())
        .unwrap();
    custom.push_str(&" ".repeat(remaining));
    let (result, requests) = model_free_call(
        vec![reply("200 OK", &[], MODERATION)],
        &[("OPENAI_CUSTOM_HEADERS", &custom)],
    );
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
    let [sent] = requests.as_slice() else {
        panic!("expected one moderation request");
    };
    assert!(sent.head.contains("x: a"));
}

include!("moderation_identity.rs");

#[rstest]
#[case::invalid_proxy(&[("HTTP_PROXY","http://127.0.0.1:99999")], "proxy")]
#[case::unsupported_proxy(&[("HTTP_PROXY","socks5://127.0.0.1:1")], "proxy")]
#[case::missing_key(&[("OPENAI_API_KEY",""),("OPENAI_CUSTOM_HEADERS","Authorization: Bearer custom")], "API")]
#[case::admin_only(&[("OPENAI_API_KEY",""),("OPENAI_ADMIN_KEY","sk-admin")], "authentication")]
fn endpoint_moderation_rejected(#[case] config: &[(&str, &str)], #[case] detail: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let Err(error) = send_moderation(listener.local_addr().unwrap(), config) else {
        panic!("request accepted")
    };
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert!(error.to_string().contains(detail));
    if detail == "authentication" {
        let payload = super::NativeErrorPayload::from_sdk_error(&error);
        assert!(payload.status_code.is_none());
        let body = payload.body.unwrap();
        assert_eq!(
            object_field(&body, "type"),
            Some(&Json::Text("TypeError".to_owned()))
        );
    }
}

#[rstest]
#[case::variants("authorization: Custom\ncontent-type: text/plain", "key", &["Bearer sk-test", "Custom"], &["application/json", "text/plain"])]
#[case::exact("Authorization: Custom\nContent-Type: text/plain", "key", &["Custom"], &["text/plain"])]
#[case::basic("Authorization: Custom\nauthorization: variant\nContent-Type: text/plain", "basic", &["Basic dTpw"], &["text/plain"])]
#[case::admin("Authorization: Custom", "admin", &["Custom"], &["application/json"])]
fn endpoint_moderation_defaults(
    #[case] custom: &str,
    #[case] source: &str,
    #[case] expected_auth: &[&str],
    #[case] expected_types: &[&str],
) {
    let server = serve_each(vec![reply("200 OK", &[], MODERATION)]).unwrap();
    let base = format!("http://u:p@{}/v1", server.address);
    let mut settings = vec![("OPENAI_CUSTOM_HEADERS", custom)];
    if source == "basic" {
        settings.push(("OPENAI_BASE_URL", base.as_str()));
    }
    if source == "admin" {
        settings.extend([("OPENAI_ADMIN_KEY", "sk-admin"), ("OPENAI_API_KEY", "")]);
    }
    send_moderation(server.address, &settings).unwrap();
    let requests = server.finish().unwrap();
    let [sent] = requests.as_slice() else {
        panic!("expected one moderation")
    };
    let values = |prefix: &str| {
        sent.head
            .lines()
            .filter_map(|line| line.strip_prefix(prefix))
            .collect::<Vec<_>>()
    };
    assert_eq!(values("authorization: "), expected_auth);
    assert_eq!(values("content-type: "), expected_types);
}

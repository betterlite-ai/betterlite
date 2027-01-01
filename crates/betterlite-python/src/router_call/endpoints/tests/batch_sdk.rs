use betterlite_config::sections::fallback_plans::Settings as FallbackSettings;
use betterlite_core::api::batch_provider_create::http::openai_batches;
use betterlite_http::client_kind::ClientKind;
use betterlite_openai::batches::sdk::{BatchesSdk as _, ClientSettings, Connection};
use betterlite_sdk::call_wrapper::error::plain_error;
use secrecy::SecretString;

const BATCH_CREATE_ARGS: &str = r#"{"model":"openai/gpt-4o","input_file_id":"file-1","endpoint":"/v1/chat/completions","completion_window":"24h"}"#;
const BATCH_READ_ARGS: &str = r#"{"batch_id":"batch-1"}"#;
const BATCH_REPLY: &str = r#"{"id":"batch-1","object":"batch","status":"in_progress","created_at":1,"input_file_id":"file-1","endpoint":"/v1/chat/completions","completion_window":"24h"}"#;

#[test]
fn endpoint_batch_phase_timeout() {
    let mut args = arguments(BATCH_READ_ARGS);
    args.insert(
        "timeout".to_owned(),
        Json::Object(arguments(r#"{"read":6,"connect":2,"write":6,"pool":6}"#)),
    );
    let (result, line, _head, _body) = call_server("aretrieve_batch", args, BATCH_REPLY);
    let GenericOutcome::Json(Json::Object(fields)) = result.unwrap() else {
        panic!("expected a batch");
    };
    assert!(line.starts_with("GET /v1/batches/batch-1 "));
    assert_eq!(fields.get("id"), Some(&Json::Text("batch-1".to_owned())));
}

#[test]
fn endpoint_batch_read_deadline() {
    let server = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            BATCH_REPLY,
        ),
        Duration::from_secs(2),
    )
    .unwrap();
    let args = arguments(&format!(
        r#"{{"batch_id":"batch-1","api_key":"sk-test","api_base":"http://{}/v1","timeout":{{"read":1,"connect":6}}}}"#,
        server.address,
    ));
    let Err(_timeout) = dispatch("aretrieve_batch", args) else {
        panic!("the provider replied after the read deadline");
    };
    assert!(
        server
            .finish()
            .unwrap()
            .line
            .starts_with("GET /v1/batches/batch-1 ")
    );
}

#[rstest]
#[case::read(r#"{"read":6,"connect":2}"#, "6.0")]
#[case::default_read(r#"{"read":null,"connect":2}"#, "600.0")]
#[case::all_phases(r#"{"read":5.5,"connect":2,"write":3,"pool":4}"#, "5.5")]
#[case::fractional_other_phases(r#"{"read":6,"connect":0.5,"write":2.5,"pool":1.5}"#, "6.0")]
#[case::zero(r#"{"read":0}"#, "0.0")]
fn endpoint_batch_creation_timeout(
    #[case] phases: &str,
    #[case] seconds: &str,
    #[values("acreate_batch", "acancel_batch", "acreate_file")] name: &str,
    #[values("timeout", "request_timeout")] field: &str,
) {
    let text = format!(r#"{{"model":"m","{field}":{phases}}}"#);
    let request = Request::parse(name, &text).unwrap();
    let expected: Json = serde_json::from_str(seconds).unwrap();
    assert_eq!(request.args.get(field), Some(&expected));
}

#[rstest]
#[case::connect(r#"{"connect":-1}"#)]
#[case::write(r#"{"write":-1}"#)]
#[case::pool(r#"{"pool":-1}"#)]
#[case::read(r#"{"read":-1}"#)]
#[case::wrong_type(r#"{"read":"1.5"}"#)]
#[case::unknown_phase(r#"{"total":5}"#)]
fn endpoint_bad_upload_phase(
    #[case] phases: &str,
    #[values("acreate_file", "acancel_batch", "acreate_batch")] name: &str,
) {
    let text = format!(r#"{{"model":"m","timeout":{phases}}}"#);
    let error = Request::parse(name, &text).unwrap_err();
    assert!(matches!(
        error,
        Error::Convert(ConvertError::Field {
            field: "timeout",
            ..
        })
    ));
}

#[rstest]
#[case::parameters(r#"{"model":"m","fallbacks":[{"m":[{"model":"m","max_retries":0}]}]}"#)]
#[case::metadata(r#"{"model":"m","fallbacks":[{"model":"m","messages":[{"base_url":"data"}]}]}"#)]
#[case::base_url(r#"{"model":"base_url","fallbacks":[{"base_url":["secondary"]}]}"#)]
#[case::api_base(r#"{"model":"api_base","fallbacks":[{"api_base":[{"model":"secondary"}]}]}"#)]
fn endpoint_batch_safe_fallback(
    #[case] text: &str,
    #[values("acreate_batch", "acreate_file")] name: &str,
) {
    let request = Request::parse(name, text).unwrap();
    assert_eq!(
        request.args.get("fallbacks"),
        arguments(text).get("fallbacks"),
    );
}

#[test]
fn endpoint_moderation_timeout() {
    let text = r#"{"model":"m","input":"hello","timeout":{"read":6,"connect":2}}"#;
    let request = Request::parse("moderation", text).unwrap();
    assert!(!request.args.contains_key("timeout"));
    assert_eq!(
        request.args.get("input"),
        Some(&Json::Text("hello".to_owned()))
    );
}

#[rstest]
#[case::connect(r#"{"read":6,"connect":-2}"#)]
#[case::write(r#"{"read":6,"write":-2}"#)]
#[case::pool(r#"{"read":6,"pool":-2}"#)]
#[case::read(r#"{"read":-2}"#)]
fn endpoint_batch_bad_phase(#[case] timeout: &str) {
    let mut args = arguments(BATCH_READ_ARGS);
    args.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    args.insert(
        "api_base".to_owned(),
        Json::Text("http://127.0.0.1:1".to_owned()),
    );
    args.insert("timeout".to_owned(), Json::Object(arguments(timeout)));
    let error = failure("aretrieve_batch", args);
    assert!(error.to_string().contains("timeout"), "{error}");
}

#[test]
fn endpoint_batch_list_ignores_headers() {
    let headers = (0..257_usize)
        .map(|index| (format!("x{index:03}"), Json::Text("x".to_owned())))
        .collect();
    let mut args = arguments(r#"{"limit":1}"#);
    args.insert("extra_headers".to_owned(), Json::Object(headers));
    let (result, line, head, _body) = call_server("alist_batches", args, r#"{"data":[]}"#);
    assert!(matches!(
        result.unwrap(),
        GenericOutcome::Json(Json::Object(_))
    ));
    assert!(line.starts_with("GET /v1/batches?limit=1 "));
    assert!(!head.contains("x000:"));
}

#[test]
fn endpoint_batch_sdk_kind() {
    let pool = outbound_client(&BTreeMap::new()).unwrap();
    let client = openai_batches(&pool)
        .get_openai_client(Connection {
            is_async: true,
            settings: ClientSettings {
                api_key: Some(SecretString::from("sk-test")),
                api_base: None,
                timeout: None,
                max_retries: None,
                organization: None,
            },
            client: None,
        })
        .unwrap()
        .unwrap();
    assert_eq!(client.kind(), ClientKind::Asynchronous);
}

#[rstest]
#[case::bad_request("400 Bad Request", "BadRequestError", 400)]
#[case::unauthorized("401 Unauthorized", "AuthenticationError", 401)]
#[case::not_found("404 Not Found", "NotFoundError", 404)]
#[case::timeout("408 Request Timeout", "Timeout", 408)]
#[case::conflict("409 Conflict", "APIError", 409)]
#[case::limited("429 Too Many Requests", "RateLimitError", 429)]
#[case::forbidden("403 Forbidden", "PermissionDeniedError", 403)]
#[case::unprocessable("422 Unprocessable Entity", "UnprocessableEntityError", 422)]
#[case::internal("500 Internal Server Error", "InternalServerError", 500)]
#[case::gateway("502 Bad Gateway", "BadGatewayError", 502)]
#[case::unavailable("503 Service Unavailable", "ServiceUnavailableError", 503)]
#[case::gateway_timeout("504 Gateway Timeout", "Timeout", 504)]
fn endpoint_batch_sdk_status(
    #[case] status: &str,
    #[case] class: &str,
    #[case] code: u16,
    #[values("acreate_batch", "aretrieve_batch", "acancel_batch", "acreate_file")] name: &str,
) {
    let body =
        r#"{"error":{"message":"denied","type":"bad_input","param":"input","code":"denied"}}"#;
    let server = serve(
        reply(
            status,
            &[("content-type", "application/json"), ("x-vendor", "vendor")],
            body,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let (text, path) = match name {
        "acreate_batch" => (BATCH_CREATE_ARGS, "POST /v1/batches "),
        "aretrieve_batch" => (BATCH_READ_ARGS, "GET /v1/batches/batch-1 "),
        "acancel_batch" => (BATCH_READ_ARGS, "POST /v1/batches/batch-1/cancel "),
        "acreate_file" => (
            r#"{"file":{"filename":"data.txt","data_base64":"YWJj"},"purpose":"assistants"}"#,
            "POST /v1/files ",
        ),
        other => panic!("unexpected batch endpoint {other}"),
    };
    let mut args = arguments(text);
    args.insert("api_key".to_owned(), Json::Text("sk-test".to_owned()));
    args.insert(
        "api_base".to_owned(),
        Json::Text(format!("http://{}/v1", server.address)),
    );
    let error = failure(name, args);
    let payload = super::NativeErrorPayload::from_endpoint_error(&error, true);
    assert_eq!(payload.kind, class);
    assert_eq!(payload.status_code, Some(code));
    let sdk = payload.sdk_body.unwrap();
    assert_eq!(sdk.kind.as_deref(), Some("bad_input"));
    assert_eq!(sdk.param.as_deref(), Some("input"));
    assert_eq!(sdk.code.as_deref(), Some("denied"));
    assert!(payload.headers.is_empty());
    let response_headers = payload.response_headers.unwrap();
    assert_eq!(
        response_headers.get("x-vendor").map(String::as_str),
        Some("vendor")
    );
    let request = server.finish().unwrap();
    assert!(request.line.starts_with(path), "{}", request.line);
}

#[rstest]
#[case::openai_batch("openai", "batch")]
#[case::openai_assistants("openai", "assistants")]
#[case::vertex_assistants("vertex_ai", "assistants")]
fn endpoint_file_passthrough(#[case] provider: &str, #[case] purpose: &str) {
    let args = arguments(&format!(
        r#"{{"file":"YQ==","purpose":"{purpose}","passthrough":true,"custom_llm_provider":"{provider}"}}"#
    ));
    let error = failure("acreate_file", args);
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    assert_eq!(payload.kind, "BadRequestError");
    assert_eq!(payload.status_code, Some(400));
    assert!(payload.message.contains("passthrough"));
    assert!(payload.response_headers.is_none());
}

#[rstest]
#[case::first(r#"{"model":"public","fallbacks":[{"public":[{"model":"public","api_base":"outside"}],"other":["backup"]}]}"#, "api_base")]
#[case::second(r#"{"model":"public","fallbacks":[{"public":["backup"],"other":[{"model":"public","base_url":"outside"}]}]}"#, "base_url")]
#[case::invalid(r#"{"model":"public","fallbacks":[{"public":123}]}"#, "fallbacks")]
fn endpoint_group_overrides(
    #[case] body: &str,
    #[case] key: &str,
    #[values("acreate_file", "acreate_batch", "moderation")] name: &str,
) {
    let error = Request::parse(name, body).unwrap_err();
    assert!(error.to_string().contains(key), "{error}");
}

#[rstest]
#[case::allowed(r#"{"api_base":"https://configured.example/v1"}"#, true)]
#[case::ordinary(r#"{"api_base":"https://backup.example/v1"}"#, true)]
#[case::window(r#"{"base_url":"https://window.example/v1"}"#, true)]
#[case::policy(r#"{"api_base":"https://policy.example/v1"}"#, true)]
#[case::unrelated(r#"{"api_base":"https://data.example/v1"}"#, false)]
#[case::default("{}", true)]
#[case::override_base(r#"{"api_base":"https://other.example/v1"}"#, false)]
#[case::override_alias(
    r#"{"api_base":"https://configured.example/v1","base_url":"https://other.example/v1"}"#,
    false
)]
fn endpoint_dispatch_destination(#[case] args: &str, #[case] allowed: bool) {
    let configured = arguments(r#"{"api_base":"https://configured.example/v1"}"#);
    let mut entries = [(
        "aembedding".to_owned(),
        registry().executor("aembedding").unwrap(),
    )];
    let plans = configured_plans();
    super::destination::guard(&mut entries, [&configured], &plans);
    let mut fields = arguments(
        r#"{"model":"openai/text-embedding-3-small","input":"hi","mock_response":[0.2]}"#,
    );
    fields.extend(arguments(args));
    let result = get_runtime().block_on(entries.first().unwrap().1.call(GenericRequest {
        call_type: "aembedding".to_owned(),
        args: fields,
        logging: None,
        caller: None,
    }));
    if allowed {
        assert!(matches!(
            result.unwrap(),
            GenericOutcome::Json(Json::Object(_))
        ));
    } else {
        let Err(error) = result else {
            panic!("sent to an untrusted destination")
        };
        assert!(error.to_string().contains("configured destination"));
    }
}

fn configured_plans() -> FallbackSettings {
    let fallbacks = serde_json::from_str(
        r#"[{"public":["simple",{"model":"backup","api_base":"https://backup.example/v1","extra_body":{"api_base":"https://data.example/v1"}}]}]"#,
    ).unwrap();
    let context_window_fallbacks =
        serde_json::from_str(r#"[{"model":"window","base_url":"https://window.example/v1"}]"#)
            .unwrap();
    let content_policy_fallbacks = serde_json::from_str(
        r#"[{"public":[{"model":"policy","api_base":"https://policy.example/v1"}]}]"#,
    )
    .unwrap();
    FallbackSettings {
        fallbacks,
        context_window_fallbacks,
        content_policy_fallbacks,
        max_fallbacks: 5,
        expose_router_debug_in_errors: false,
    }
}

#[test]
fn endpoint_vertex_upload() {
    let args = arguments(
        r#"{"file":"YQ==","purpose":"batch","passthrough":true,"custom_llm_provider":"vertex_ai"}"#,
    );
    let error = failure("acreate_file", args);
    assert!(
        matches!(&error, GenericError::UnknownCallType(operation) if operation == "vertex_ai.acreate_file")
    );
    let payload = super::NativeErrorPayload::from_sdk_error(&error);
    assert_eq!(payload.kind, "ValueError");
    assert!(payload.message.contains("vertex_ai.acreate_file"));
}

#[test]
fn endpoint_vertex_bridge() {
    let mut entries = [(
        "acreate_file".to_owned(),
        registry().executor("acreate_file").unwrap(),
    )];
    super::destination::guard(&mut entries, [], &FallbackSettings::default());
    let args = arguments(
        r#"{"file":"YQ==","purpose":"batch","passthrough":true,"custom_llm_provider":"vertex_ai"}"#,
    );
    let result = get_runtime().block_on(entries.first().unwrap().1.call(GenericRequest {
        call_type: "acreate_file".to_owned(),
        args,
        logging: None,
        caller: None,
    }));
    let Err(GenericError::Failed(failure)) = result else {
        panic!("expected the unavailable operation to carry its class through the walk")
    };
    let walked = GenericError::from(failure.cause.class());
    let payload = super::NativeErrorPayload::from_sdk_error(&walked);
    assert_eq!(payload.kind, "ValueError");
    assert!(payload.message.contains("vertex_ai.acreate_file"));
}

#[test]
fn endpoint_plain_bridge() {
    let message = "no executor is registered for the call type vertex_ai.acreate_file";
    let error = GenericError::from(plain_error(message));
    let walked = provider::error::bridge_error(error);
    let payload = super::NativeErrorPayload::from_sdk_error(&walked);
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.message, message);
}

#[rstest]
#[case::at_limit(1018, true)]
#[case::over_limit(1019, false)]
fn endpoint_fallback_count(#[case] count: usize, #[case] allowed: bool) {
    let groups = vec!["backup"; count];
    let list = serde_json::to_string(&groups).unwrap();
    let body = format!(
        r#"{{"model":"m","fallbacks":[{{"m":{list}}}],"context_window_fallbacks":["b"],"content_policy_fallbacks":[]}}"#
    );
    check_fallback_limit(&body, allowed, "1024");
}

#[rstest]
#[case::at_limit(0xFFF9, true)]
#[case::over_limit(0xFFFA, false)]
fn endpoint_fallback_bytes(#[case] length: usize, #[case] allowed: bool) {
    let name = "x".repeat(length);
    let body = format!(
        r#"{{"model":"m","fallbacks":[{{"m":[{{"model":"{name}"}}]}}],"content_policy_fallbacks":["b"]}}"#
    );
    check_fallback_limit(&body, allowed, "64 KiB");
}

#[test]
fn endpoint_fallback_preflight() {
    let name = "x".repeat(0x0001_0000);
    let body = format!(
        r#"{{"model":"m","fallbacks":[false],"content_policy_fallbacks":[{{"model":"{name}"}}]}}"#
    );
    check_fallback_limit(&body, false, "64 KiB");
}

fn check_fallback_limit(body: &str, allowed: bool, limit: &str) {
    let result = Request::parse("acreate_file", body);
    if allowed {
        result.unwrap();
    } else {
        let error = result.unwrap_err();
        assert!(error.to_string().contains(limit), "{error}");
    }
}

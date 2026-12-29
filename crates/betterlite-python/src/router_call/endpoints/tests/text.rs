use super::provider::{text_options, text_reply};
use crate::moderation::convert::{NativeTextErrorPayload, TextCallWire};
use crate::moderation::session::TextSession;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http_fixture::error::FixtureError;
use betterlite_sdk::router_single_calls::support::JsonStream;
use std::fmt::Write as _;

const TEXT_REPLY: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"gpt-3.5-turbo-instruct","choices":[{"index":0,"text":"hi","logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

#[rstest]
#[case::disabled(false)]
#[case::enabled(true)]
fn endpoint_native_text(#[case] allow_override: bool) {
    let args = format!(
        r#"{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","max_tokens":3,"litellm_trace_id":"trace","allow_client_keepalive_override":{allow_override},"use_in_pass_through":false,"use_litellm_proxy":false,"use_xai_oauth":false,"merge_reasoning_content_in_choices":false}}"#
    );
    let (result, line, body) = resource("text_completion", &args, TEXT_REPLY, "200 OK");
    assert!(line.starts_with("POST /v1/completions"));
    let sent = arguments(&body);
    assert_eq!(sent.get("prompt"), Some(&Json::Text("cat".to_owned())));
    let tokens = Number::from(3_u8);
    assert_eq!(sent.get("max_tokens"), Some(&Json::Number(tokens)));
    assert!(!sent.contains_key("allow_client_keepalive_override"));
    assert!(!sent.contains_key("litellm_trace_id"));
    let answer = result.unwrap();
    assert!(matches!(answer, GenericOutcome::Json(Json::Object(_))));
}

#[rstest]
#[case::response(r#"{"mock_response":"local"}"#)]
#[case::timeout(r#"{"mock_timeout":true,"timeout":1}"#)]
#[case::tool_calls(r#"{"mock_tool_calls":[{"id":"call","type":"function","function":{"name":"weather","arguments":"{}"}}]}"#)]
#[case::with_system_prompt(
    r#"{"mock_response":"local","litellm_system_prompt":"write in French"}"#
)]
fn endpoint_text_mock(
    #[case] options: &str,
    #[values(TEXT_MODEL, "text-completion-inception/mercury-coder")] model: &str,
) {
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let mut args = text_args(server.address, model);
    args.extend(arguments(options));
    let result = dispatch("text_completion", args);
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    let GenericOutcome::Json(body) = result.unwrap() else {
        panic!("expected local completion")
    };
    let messages: Json = serde_json::from_str(r#"[{"role":"user","content":"cat"}]"#).unwrap();
    assert_eq!(chat_handoff(&body), Some((messages, false)));
}

#[rstest]
#[case::headers(r#"{"headers":{"x-test":"base"}}"#, "base")]
#[case::null_scope(
    r#"{"headers":{"x-test":"base"},"provider_specific_header":null}"#,
    "base"
)]
#[case::extra_headers(
    r#"{"headers":{"x-test":"base"},"extra_headers":{"x-test":"extra"}}"#,
    "extra"
)]
#[case::provider(r#"{"extra_headers":{"x-test":"extra"},"provider_specific_header":{"custom_llm_provider":"text-completion-openai","extra_headers":{"x-test":"provider"}}}"#, "provider")]
#[case::scopes(r#"{"provider_specific_header":[{"custom_llm_provider":"text-completion-openai","extra_headers":{"x-test":"first"}},{"custom_llm_provider":"other, text-completion-openai","extra_headers":{"x-test":"last"}},{"custom_llm_provider":"openai","extra_headers":{"x-test":"wrong","x-private":"wrong"}}]}"#, "last")]
#[case::affinity(
    r#"{"provider_affinity_header":"x-test","litellm_session_id":"stable"}"#,
    "stable"
)]
#[case::metadata(
    r#"{"provider_affinity_header":"x-test","metadata":{"session_id":"session"}}"#,
    "session"
)]
#[case::litellm_metadata(
    r#"{"provider_affinity_header":"x-test","litellm_metadata":{"session_id":"session"}}"#,
    "session"
)]
#[case::existing(r#"{"provider_affinity_header":"X-Test","litellm_session_id":"stable","headers":{"x-test":"explicit"}}"#, "explicit")]
fn endpoint_text_headers(
    #[case] options: &str,
    #[case] expected: &str,
    #[values("text_completion", "atext_completion")] name: &str,
) {
    let mut args = arguments(r#"{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat"}"#);
    args.extend(arguments(options));
    let headers = args
        .entry("headers".to_owned())
        .or_insert_with(|| Json::Object(RequestMap::new()));
    let Json::Object(base) = headers else {
        panic!("expected header map")
    };
    base.insert("x-kept".to_owned(), Json::Text("yes".to_owned()));
    let (result, _line, head, body) = call_server(name, args, TEXT_REPLY);
    assert!(matches!(result.unwrap(), GenericOutcome::Json(_)));
    assert!(head.contains(&format!("x-test: {expected}")));
    assert!(head.contains("x-kept: yes"));
    assert!(!head.contains("x-private"));
    assert!(!body.contains("headers"));
    assert!(!body.contains("metadata"));
    assert!(!body.contains("session_id"));
}

const AFFINITY: &str = r#"{"provider_affinity_header":"x-session","litellm_session_id":"stable"}"#;
#[rstest]
#[case::merged("{}")]
#[case::affinity(AFFINITY)]
fn endpoint_text_header_casing(
    #[case] affinity: &str,
    #[values("text_completion", "atext_completion")] name: &str,
) {
    let mut args = arguments(
        r#"{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","headers":{"x-test":"base"},"extra_headers":{"X-Test":"extra"}}"#,
    );
    args.extend(arguments(affinity));
    let (result, _line, head, _body) = call_server(name, args, TEXT_REPLY);
    result.unwrap();
    let values: Vec<&str> = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .filter(|(key, _)| key.eq_ignore_ascii_case("x-test"))
        .flat_map(|(_, value)| value.split(',').map(str::trim))
        .collect();
    assert_eq!(values, ["base", "extra"]);
}

#[test]
fn endpoint_text_affinity_at_header_limit() {
    let mut args = arguments(r#"{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat"}"#);
    args.extend(arguments(AFFINITY));
    let headers = (0_u16..255).map(|id| (format!("x-{id}"), Json::Text("yes".to_owned())));
    args.insert("headers".to_owned(), Json::Object(headers.collect()));
    let (result, _line, head, _body) = call_server("text_completion", args, TEXT_REPLY);
    result.unwrap();
    assert!(head.contains("x-session: stable"));
}

#[rstest]
#[case::openai("openai/gpt-3.5-turbo-instruct")]
#[case::inception("text-completion-inception/mercury-coder")]
fn endpoint_text_bad_session(#[case] model: &str) {
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let mut args = text_args(server.address, model);
    args.extend(arguments(INVALID_AFFINITY));
    let error = failure("atext_completion", args);
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "BadRequestError");
    assert_eq!(payload.status_code, Some(400));
}

const INVALID_AFFINITY: &str =
    r#"{"provider_affinity_header":"x-session","litellm_session_id":"bad\nsession"}"#;
const TOOL_MOCK: &str = r#"{"tool_choice":"required","mock_response":"mocked"}"#;
const LLAMA: &str = "fireworks_ai/llama-v3p1-8b-instruct";
const LOCAL_MOCK: &str = r#"{"mock_response":"local"}"#;

const HIGH_MOCK: &str = r#"{"reasoning_effort":"high","mock_response":"local"}"#;
const UNSUPPORTED_TEXT: Option<&str> = Some("UnsupportedParamsError");

#[rstest]
#[case::mock(TEXT_MODEL, LOCAL_MOCK, UNSUPPORTED_TEXT)]
#[case::affinity(TEXT_MODEL, INVALID_AFFINITY, UNSUPPORTED_TEXT)]
#[case::explicit_text("text-completion-openai/gpt-4o", INVALID_AFFINITY, UNSUPPORTED_TEXT)]
#[case::chat("openai/gpt-4o", INVALID_AFFINITY, Some("BadRequestError"))]
#[case::together_mock("together_ai/model", LOCAL_MOCK, None)]
#[case::firerouter("fireworks_ai/firerouter/long-context", TOOL_MOCK, None)]
#[case::no_alias(LLAMA, TOOL_MOCK, UNSUPPORTED_TEXT)]
#[case::alias(
    LLAMA,
    r#"{"base_model":"firerouter/long-context","tool_choice":"required","mock_response":"mocked"}"#,
    None
)]
#[case::prefixed("together_ai/Qwen/Qwen3.6-Plus", HIGH_MOCK, None)]
#[case::namespaced(
    "Qwen/Qwen3.6-Plus",
    r#"{"custom_llm_provider":"together_ai","reasoning_effort":"high","mock_response":"local"}"#,
    None
)]
#[case::together_affinity("together_ai/model", INVALID_AFFINITY, Some("BadRequestError"))]
#[case::together_unsupported("together_ai/model", HIGH_MOCK, UNSUPPORTED_TEXT)]
#[case::inception_count(
    "text-completion-inception/mercury-coder",
    r#"{"n":2,"mock_response":"local"}"#,
    UNSUPPORTED_TEXT
)]
fn endpoint_text_rejects_before_mock_or_affinity(
    #[case] model: &str,
    #[case] options: &str,
    #[case] expected: Option<&str>,
) {
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let mut args = text_args(server.address, model);
    args.extend(arguments(r#"{"max_completion_tokens":2}"#));
    args.extend(arguments(options));
    let result = dispatch("text_completion", args);
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    match result {
        Err(error) => {
            let payload = super::NativeErrorPayload::from_generic_error(&error);
            assert_eq!(Some(payload.kind.as_str()), expected);
            assert_eq!(payload.status_code, Some(400));
        }
        Ok(GenericOutcome::Json(body)) => {
            assert_eq!(expected, None);
            assert!(chat_handoff(&body).is_some());
        }
        Ok(GenericOutcome::Bytes(_) | GenericOutcome::Http(_) | GenericOutcome::Stream(_)) => {
            panic!("expected a local completion or a parameter error")
        }
    }
}

#[test]
fn endpoint_text_global_drop() {
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let env = BTreeMap::from([("LITELLM_DROP_PARAMS".to_owned(), "true".to_owned())]);
    let executor = executors_with(env).executor("text_completion").unwrap();
    let request = GenericRequest {
        call_type: "text_completion".to_owned(),
        args: arguments(&format!(
            r#"{{"model":"gpt-3.5-turbo-instruct","prompt":"cat","api_key":"sk-test","api_base":"http://{}/v1","max_completion_tokens":2,"drop_params":false,"mock_response":"local"}}"#,
            server.address
        )),
        logging: None,
        caller: None,
    };
    let GenericOutcome::Json(body) = get_runtime().block_on(executor.call(request)).unwrap() else {
        panic!("expected the local completion")
    };
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    assert!(chat_handoff(&body).is_some());
}

#[rstest]
#[case::together(
    r#"{"model":"together_ai/model","max_completion_tokens":2,"drop_params":false}"#,
    "InternalServerError",
    500
)]
#[case::together_drop(
    r#"{"model":"together_ai/model","max_completion_tokens":2,"drop_params":true}"#,
    "InternalServerError",
    500
)]
#[case::no_hint(
    r#"{"model":"together_ai/other","reasoning_effort":"low"}"#,
    "UnsupportedParamsError",
    400
)]
#[case::context(r#"{"model":"gpt-3.5-turbo-instruct","context_management":{"edits":[]},"mock_response":"local"}"#, "UnsupportedParamsError", 400)]
fn endpoint_text_option_error(#[case] options: &str, #[case] kind: &str, #[case] status: u16) {
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let mut args = arguments(&format!(
        r#"{{"prompt":"cat","api_key":"sk-test","api_base":"http://{}/v1"}}"#,
        server.address
    ));
    args.extend(arguments(options));
    let error = failure("text_completion", args);
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, kind);
    assert_eq!(payload.status_code, Some(status));
}

#[rstest]
#[case::fireworks(
    "fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct",
    r#"{"seed":7,"logit_bias":{"12":-3},"stream_options":{"include_usage":true,"include_obfuscation":true}}"#
)]
#[case::inception("text-completion-inception/mercury-coder", r#"{"temperature":0.5}"#)]
fn endpoint_text_mapped_options(
    #[case] model: &str,
    #[case] expected: &str,
    #[values(false, true)] drop_params: bool,
) {
    let mut args = arguments(&format!(
        r#"{{"model":"{model}","prompt":"cat","drop_params":{drop_params}}}"#,
    ));
    let options = arguments(expected);
    args.extend(options.clone());
    if model.starts_with("text-completion-inception/") {
        args.extend(arguments(r#"{"allowed_openai_params":["temperature"]}"#));
    }
    let (result, _line, _head, body) = call_server("text_completion", args, TEXT_REPLY);
    result.unwrap();
    let sent = arguments(&body);
    assert!(!sent.contains_key("allowed_openai_params"));
    for (name, value) in options {
        assert_eq!(sent.get(&name), Some(&value), "{name}");
    }
}

#[test]
fn endpoint_text_inception_wire() {
    let args = arguments(
        r#"{"model":"text-completion-inception/mercury-coder","prompt":"cat","headers":{"x-test":"base"},"extra_headers":{"X-Test":"extra"},"extra_query":{"audit":1},"extra_body":{"note":"keep"}}"#,
    );
    let (result, line, head, body) = call_server("text_completion", args, TEXT_REPLY);
    result.unwrap();
    assert!(line.starts_with("POST /v1/fim/completions?audit=1 "));
    assert!(!head.to_ascii_lowercase().contains("x-test:"));
    let sent = arguments(&body);
    assert!(!sent.contains_key("extra_query"));
    assert!(!sent.contains_key("audit"));
    assert_eq!(sent.get("note"), Some(&Json::Text("keep".to_owned())));
}

#[test]
fn endpoint_text_inception_defaults() {
    let args = arguments(
        r#"{"model":"text-completion-inception/mercury-coder","prompt":"cat","user":"reader","n":1}"#,
    );
    let (result, _line, _head, body) = call_server("text_completion", args, TEXT_REPLY);
    result.unwrap();
    let sent = arguments(&body);
    assert!(!sent.contains_key("user"));
    assert!(!sent.contains_key("n"));
}

#[rstest]
#[case::fireworks("fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct")]
#[case::inception("text-completion-inception/mercury-coder")]
fn endpoint_text_provider_limit(
    #[case] model: &str,
    #[values(
        (r#""max_tokens":8"#, 8_u8),
        (r#""max_completion_tokens":5"#, 5_u8),
        (r#""max_completion_tokens":5,"max_tokens":8"#, 5_u8),
        (r#""max_tokens":8,"max_completion_tokens":5"#, 5_u8)
    )]
    limits: (&str, u8),
) {
    let (options, expected) = limits;
    let args = arguments(&format!(
        r#"{{"model":"{model}","prompt":"cat",{options},"drop_params":true}}"#,
    ));
    let (result, _line, _head, body) = call_server("text_completion", args, TEXT_REPLY);
    result.unwrap();
    let fields = arguments(&body);
    assert_eq!(
        fields.get("max_tokens"),
        Some(&Json::Number(Number::from(expected)))
    );
    assert!(!fields.contains_key("max_completion_tokens"));
}

#[rstest]
#[case::guided("", "", r#"{"type":"json_schema","json_schema":{"name":"choice","schema":{"type":"string","enum":["yes","no"]}}}"#)]
#[case::explicit(
    r#","response_format":{"type":"json_object"}"#,
    r#","response_format":{"type":"text"}"#,
    r#"{"type":"json_object"}"#
)]
fn endpoint_text_fireworks_extra_body(
    #[case] response_format: &str,
    #[case] nested_format: &str,
    #[case] expected: &str,
) {
    let args = arguments(&format!(
        r#"{{"model":"fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct","prompt":"cat","extra_body":{{"best_of":3,"guided_choice":["yes","no"],"note":"keep"{nested_format}}}{response_format}}}"#,
    ));
    let (result, _line, _head, body) = call_server("text_completion", args, TEXT_REPLY);
    result.unwrap();
    let fields = arguments(&body);
    let format: Json = serde_json::from_str(expected).unwrap();
    assert_eq!(fields.get("response_format"), Some(&format));
    assert_eq!(fields.get("note"), Some(&Json::Text("keep".to_owned())));
    assert!(!fields.contains_key("best_of"));
    assert!(!fields.contains_key("guided_choice"));
}

#[rstest]
fn endpoint_text_parse_limits(
    #[values(
        "provider_specific_header",
        "allowed_openai_params",
        "additional_drop_params"
    )]
    field: &str,
    #[values(true, false)] bytes: bool,
    #[values("text_completion", "atext_completion")] name: &str,
) {
    let mut args = arguments(r#"{"model":"m","prompt":"cat"}"#);
    args.insert(field.to_owned(), text_limit_value(field, bytes));
    let body = serde_json::to_string(&args).unwrap();
    let error = Request::parse(name, &body).unwrap_err();
    assert!(error.to_string().contains(field), "{error}");
}

#[rstest]
#[case::scopes("provider_specific_header")]
#[case::drops("additional_drop_params")]
fn endpoint_text_limits_before_tree(#[case] field: &str) {
    let list = serde_json::to_string(&text_limit_value(field, false)).unwrap();
    // Materializing the tail would hit Serde's recursion limit before checking the option count.
    let tail = format!("{}0{}", "[".repeat(150), "]".repeat(150));
    let body = format!(r#"{{"model":"m","prompt":"cat","{field}":{list},"tail":{tail}}}"#);
    let error = Request::parse("text_completion", &body).unwrap_err();
    assert!(error.to_string().contains(field), "{error}");
}

#[rstest]
#[case::at_limit(1020, true)]
#[case::over_limit(1021, false)]
fn endpoint_text_parse_nodes(#[case] count: usize, #[case] accepted: bool) {
    let headers: RequestMap = (0..count)
        .map(|index| (format!("x-{index}"), Json::Text("[],}:".to_owned())))
        .collect();
    let encoded = serde_json::to_string(&headers).unwrap();
    let body = format!(
        r#"{{"model":"m","prompt":"cat","provider_specific_header":[{{"custom_llm_provider":"other","extra_headers":{encoded}}}]}}"#
    );
    let parsed = Request::parse("atext_completion", &body);
    if accepted {
        parsed.unwrap();
    } else {
        let error = parsed.unwrap_err().to_string();
        assert!(error.contains("provider_specific_header"), "{error}");
    }
}

#[test]
fn endpoint_text_parse_boundary() {
    let escaped_path = format!(r#""{}""#, r"\u0078".repeat(256));
    let encoded = format!("[{}]", vec![escaped_path; 256].join(","));
    let body = format!(r#"{{"model":"m","prompt":"cat","additional_drop_params":{encoded}}}"#);
    Request::parse("text_completion", &body).unwrap();
}

#[test]
fn endpoint_text_raw_limit() {
    let request = r#"{"model":"m","prompt":"cat"}"#;
    let limit = TransportLimits::DEFAULT.body_bytes;
    let padding = limit.saturating_sub(request.len());
    let mut body = format!("{request}{}", " ".repeat(padding));
    Request::parse("text_completion", &body).unwrap();
    body.push(' ');
    let error = Request::parse("text_completion", &body).unwrap_err();
    assert!(error.to_string().contains("16 MiB"), "{error}");
}

#[rstest]
#[case::affinity_bytes("litellm_session_id", false)]
#[case::affinity_count("headers", false)]
#[case::scopes_count("provider_specific_header", false)]
#[case::scopes_bytes("provider_specific_header", true)]
#[case::allowed_count("allowed_openai_params", false)]
#[case::allowed_bytes("allowed_openai_params", true)]
#[case::drops_count("additional_drop_params", false)]
#[case::drops_bytes("additional_drop_params", true)]
fn endpoint_text_option_limits(#[case] field: &str, #[case] bytes: bool) {
    let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
    let mut args = text_args(server.address, "openai/gpt-3.5-turbo-instruct");
    args.extend(arguments(AFFINITY));
    args.insert(field.to_owned(), text_limit_value(field, bytes));
    if matches!(field, "additional_drop_params" | "allowed_openai_params") {
        let mut wire = TextCallWire::default();
        wire.arguments
            .extra
            .insert(field.to_owned(), text_limit_value(field, bytes));
        let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
        let result = get_runtime().block_on(direct_text(&session, wire));
        let error = NativeTextErrorPayload::from_class(&result.err().unwrap().0);
        assert!(error.message.contains(field));
    }
    let error = failure("text_completion", args);
    assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    let merged = matches!(field, "litellm_session_id" | "headers");
    let expected = if merged { "extra_headers" } else { field };
    assert!(payload.message.contains(expected));
}

fn text_limit_value(field: &str, bytes: bool) -> Json {
    let oversized = || Json::Text("x".repeat(0x0001_0001));
    match (field, bytes) {
        ("litellm_session_id", _) => oversized(),
        ("headers", _) => Json::Object(
            (0_u16..256)
                .map(|id| (format!("x-{id}"), Json::Text("yes".to_owned())))
                .collect(),
        ),
        ("provider_specific_header", true) => Json::List(vec![Json::Object(RequestMap::from([(
            "custom_llm_provider".to_owned(),
            oversized(),
        )]))]),
        ("provider_specific_header", false) => {
            let other = arguments(r#"{"custom_llm_provider":"unmatched"}"#);
            Json::List(vec![Json::Object(other); 257])
        }
        ("additional_drop_params" | "allowed_openai_params", true) => Json::List(vec![oversized()]),
        ("additional_drop_params" | "allowed_openai_params", false) => {
            Json::List(vec![Json::Text("temperature".to_owned()); 257])
        }
        _ => panic!("unexpected field"),
    }
}

#[rstest]
#[case::alias("", true)]
#[case::explicit(r#","timeout":6"#, false)]
fn endpoint_text_deadline(#[case] explicit: &str, #[case] expires: bool) {
    let headers = [("content-type", "application/json")];
    let response = reply("200 OK", &headers, TEXT_REPLY);
    let server = serve(response, Duration::from_secs(2)).unwrap();
    let args = arguments(&format!(
        r#"{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","api_key":"sk-test","api_base":"http://{}/v1","request_timeout":1.5{explicit}}}"#,
        server.address
    ));
    let result = dispatch("text_completion", args);
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/completions "));
    if expires {
        let Err(error) = result else {
            panic!("expected the request deadline to expire")
        };
        let payload = super::NativeErrorPayload::from_generic_error(&error);
        assert_eq!(payload.kind, "Timeout");
        assert_eq!(payload.status_code, Some(408));
    } else {
        assert!(matches!(result.unwrap(), GenericOutcome::Json(_)));
    }
}

#[rstest]
#[case::system(r#","supports_system_message":true"#, r#"["write in French","cat"]"#)]
#[case::default_support("", r#"["write in French","cat"]"#)]
#[case::merged(r#","supports_system_message":false"#, r#""write in French cat""#)]
fn endpoint_text_system_prompt(#[case] support: &str, #[case] expected: &str) {
    let args = arguments(&format!(
        r#"{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","litellm_system_prompt":"write in French"{support}}}"#,
    ));
    let (result, _line, _head, body) = call_server("text_completion", args, TEXT_REPLY);
    assert!(matches!(result.unwrap(), GenericOutcome::Json(_)));
    let prompt: Json = serde_json::from_str(expected).unwrap();
    assert_eq!(arguments(&body).get("prompt"), Some(&prompt));
}

#[rstest]
fn endpoint_text_complete(#[values("text_completion", "atext_completion")] name: &str) {
    let chunks = concat!(
        "data: {\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"created\":1,\"model\":\"gpt-3.5-turbo-instruct\",",
        "\"choices\":[{\"index\":0,\"text\":\"bon\",\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"created\":1,\"model\":\"gpt-3.5-turbo-instruct\",",
        "\"choices\":[{\"index\":0,\"text\":\"jour\",\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    );
    let events = reply("200 OK", &[("content-type", "text/event-stream")], chunks);
    let server = serve(events, Duration::ZERO).unwrap();
    let args = arguments(&format!(
        r#"{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","api_key":"sk-test","api_base":"http://{}/v1","stream":true,"complete_response":true,"extra_headers":{{"Authorization":"Bearer caller-credential"}}}}"#,
        server.address
    ));
    let assembled = collected_text(name, args).unwrap();
    let Some(Json::List(choices)) = object_field(&assembled, "choices") else {
        panic!("missing assembled choices")
    };
    let message = object_field(&choices[0], "message").unwrap();
    let expected = Json::Text("bonjour".to_owned());
    assert_eq!(object_field(message, "content"), Some(&expected));
    let request = server.finish().unwrap();
    let head = &request.head;
    assert!(head.contains("authorization: Bearer caller-credential"));
    assert!(!request.body.contains("caller-credential"));
    let sent = arguments(&request.body);
    assert_eq!(sent.get("stream"), Some(&Json::Bool(true)));
}

#[rstest]
#[case::stream(r#"{"complete_response":false}"#, true, false)]
#[case::complete(r#"{"complete_response":true}"#, false, true)]
#[case::default_null(r#"{"complete_response":null}"#, true, true)]
#[case::default_absent("{}", true, true)]
fn endpoint_text_chat_complete(
    #[case] input: &str,
    #[case] default: bool,
    #[case] assembled: bool,
) {
    let mut args = arguments(input);
    let defaults = arguments(&format!(r#"{{"complete_response":{default}}}"#));
    text_options::complete_default(&mut args, &defaults);
    let complete = text_reply::take_complete_response(&mut args).unwrap();
    let chunk = br#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
    let source = PrefetchedSource::new(vec![Ok(chunk.to_vec())]);
    let relay = Relay::Events(Box::new(source));
    let pending = AsyncAnswer::Stream(Box::new(JsonStream(Box::new(relay))));
    let finished = text_reply::finish_chat(pending, complete);
    match (assembled, get_runtime().block_on(finished).unwrap()) {
        (true, AsyncAnswer::Response(body)) => assert!(matches!(
            *body, Json::Object(fields)
                if fields.get("object") == Some(&Json::Text("chat.completion".to_owned()))
        )),
        (false, AsyncAnswer::Stream(mut stream)) => {
            let found = get_runtime().block_on(stream.next_chunk()).unwrap();
            let expected: Json = serde_json::from_slice(chunk).unwrap();
            assert_eq!(found, Some(expected));
        }
        _ => panic!("unexpected chat completion answer"),
    }
}

#[rstest]
#[case::bytes(129, 0x0002_0000)]
#[case::chunks(4097, 1)]
fn endpoint_text_stream_limit(#[case] count: usize, #[case] bytes: usize) {
    let text = "x".repeat(bytes);
    let mut body = String::new();
    for id in 0..count {
        let prefix = if bytes > 1 {
            id.to_string()
        } else {
            String::new()
        };
        writeln!(
            &mut body,
            "data: {{\"id\":\"cmpl-{id}\",\"object\":\"text_completion\",\"created\":1,\"model\":\"gpt-3.5-turbo-instruct\",\"choices\":[{{\"index\":0,\"text\":\"{prefix}{text}\",\"finish_reason\":null}}]}}\n",
        )
        .unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    let events = reply("200 OK", &[("content-type", "text/event-stream")], &body);
    let server = serve(events, Duration::ZERO).unwrap();
    let mut args = text_args(server.address, "openai/gpt-3.5-turbo-instruct");
    args.extend(arguments(r#"{"stream":true,"complete_response":true}"#));
    let error = collected_text("atext_completion", args).unwrap_err();
    let payload = super::NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.status_code, Some(500));
    assert!(payload.message.contains("4096 chunks or 16 MiB"));
    let sent = server.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/completions "));
}

const LEGACY: &str = r#"{"best_of":2,"echo":true,"suffix":"end"}"#;
const WINDOWS: &str = r#"{"context_window_fallbacks":[]}"#;
const POLICIES: &str = r#"{"content_policy_fallbacks":[]}"#;
#[rstest]
#[case::nested_headers(
    r#"{"extra_body":{"headers":{"x-inner":"body"},"extra_headers":{"x-extra":"body"}}}"#,
    r#"{"headers":{"x-inner":"body"},"extra_headers":{"x-extra":"body"}}"#
)]
#[case::provider_body(
    r#"{"extra_body":{"model":"wrong","max_tokens":5,"top_k":4},"max_tokens":3,"top_k":7}"#,
    r#"{"max_tokens":5,"top_k":7}"#
)]
#[case::extra_query(r#"{"extra_query":{"foo":"bar"}}"#, r#"{"extra_query":{"foo":"bar"}}"#)]
#[case::session_id(
    r#"{"session_id":"session","provider_affinity_header":"x-session"}"#,
    r#"{"session_id":"session"}"#
)]
#[case::drop_fields(r#"{"additional_drop_params":["max_tokens","note","extra_body.options.hide"],"max_tokens":2,"extra_body":{"note":"private","options":{"hide":1,"keep":2}}}"#,r#"{"options":{"keep":2}}"#)]
#[case::drop_body(
    r#"{"additional_drop_params":["extra_body"],"extra_body":{"note":3},"top_k":6}"#,
    "{}"
)]
#[case::drop_params(r#"{"drop_params":true,"max_completion_tokens":2}"#, "{}")]
#[case::drop_context(r#"{"drop_params":true,"context_management":{"edits":[]}}"#, "{}")]
#[case::drop_stream(r#"{"stream":false,"additional_drop_params":["stream"]}"#, "{}")]
#[case::unlimited_read(r#"{"timeout":{"connect":2,"read":null,"pool":2,"write":2}}"#, "{}")]
#[case::unlimited_request_read(
    r#"{"request_timeout":{"connect":2,"read":null,"pool":2,"write":2}}"#,
    "{}"
)]
#[case::timeout_precedence(
    r#"{"timeout":6,"request_timeout":{"connect":2,"read":null,"pool":2,"write":2}}"#,
    "{}"
)]
#[case::default_headers(r#"{"default_headers":{"x-inner":"private"}}"#, "{}")]
#[case::organization(r#"{"organization":"unused"}"#, "{}")]
#[case::prompt_cache_retention(r#"{"prompt_cache_retention":"24h"}"#, "{}")]
#[case::engine(r#"{"engine":"ignored"}"#, "{}")]
#[case::disabled_timeout(r#"{"mock_timeout":false}"#, "{}")]
#[case::empty_mock(r#"{"mock_response":""}"#, "{}")]
#[case::empty_tools(r#"{"mock_tool_calls":[]}"#, r#"{"mock_tool_calls":[]}"#)]
#[case::trace(
    r#"{"litellm_trace_id":"trace","_litellm_private":"private","litellm_call_id":"call"}"#,
    "{}"
)]
#[case::provider_credentials(r#"{"aws_region_name":"region","vertex_project":"project"}"#, "{}")]
#[case::allowed_fails(r#"{"allowed_fails":3}"#, r#"{"allowed_fails":3}"#)]
#[case::content_policy(POLICIES, POLICIES)]
#[case::context_window(WINDOWS, WINDOWS)]
#[case::mock_delay(r#"{"mock_delay":0}"#, r#"{"mock_delay":0}"#)]
#[case::nested_controls(r#"{"extra_body":{"mock_response":"body","litellm_trace_id":"nested"},"litellm_trace_id":"request"}"#,r#"{"mock_response":"body","litellm_trace_id":"nested"}"#)]
#[case::generated_session(r#"{"provider_affinity_header":"x-session","litellm_session_id":"session","metadata":{"litellm_session_id_generated":true}}"#, "{}")]
#[case::legacy_options(LEGACY, LEGACY)]
fn endpoint_text_body(#[case] options: &str, #[case] expected: &str) {
    let mut args = arguments(r#"{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat"}"#);
    args.extend(arguments(options));
    let sent_session = args.contains_key("session_id");
    let (result, _line, head, body) = call_server("text_completion", args, TEXT_REPLY);
    assert!(matches!(result.unwrap(), GenericOutcome::Json(_)));
    assert!(!head.contains("x-inner"));
    assert!(!head.contains("x-extra"));
    assert_eq!(head.contains("x-session: session"), sent_session);
    let mut sent = arguments(r#"{"model":"gpt-3.5-turbo-instruct","prompt":"cat"}"#);
    sent.extend(arguments(expected));
    assert_eq!(arguments(&body), sent);
}

#[rstest]
#[case::max_retries(r#"{"max_retries":3}"#, 3)]
#[case::num_retries(r#"{"num_retries":2,"max_retries":3}"#, 2)]
#[case::metadata(
    r#"{"metadata":{"model_group":"public"},"max_retries":3,"num_retries":2}"#,
    0
)]
#[case::litellm_metadata(r#"{"litellm_metadata":{"model_group":"public"},"max_retries":3}"#, 0)]
fn endpoint_text_retries(#[case] options: &str, #[case] retries: u8) {
    let wire = prepared_wire(options);
    let expected = Json::Number(Number::from(retries));
    let sent = arguments(&serde_json::to_string(&wire.arguments.provider_options.params).unwrap());
    assert_eq!(sent.get("max_retries"), Some(&expected));
    assert_eq!(sent.len(), 1);
    assert!(wire.arguments.extra.is_empty());
}

#[rstest]
#[case::request_timeout(r#"{"request_timeout":3}"#, 3)]
#[case::timeout(r#"{"timeout":2,"request_timeout":3}"#, 2)]
#[case::phases(r#"{"timeout":{"connect":1,"read":4}}"#, 4)]
#[case::unlimited_read(r#"{"timeout":{"connect":2,"read":null,"pool":2,"write":2}}"#, 600)]
#[case::unlimited_alias(
    r#"{"request_timeout":{"connect":2,"read":null,"pool":2,"write":2}}"#,
    600
)]
#[case::override_alias(
    r#"{"timeout":6,"request_timeout":{"connect":2,"read":null,"pool":2,"write":2}}"#,
    6
)]
#[case::force_timeout(r#"{"force_timeout":1}"#, 600)]
fn endpoint_text_timeout(#[case] options: &str, #[case] seconds: u64) {
    let wire = prepared_wire(options);
    let provider = wire.arguments.custom_llm_provider.as_deref();
    assert_eq!(provider, Some("openai"));
    let duration = Duration::try_from_secs_f64(wire.arguments.timeout.unwrap()).unwrap();
    assert_eq!(duration, Duration::from_secs(seconds));
    assert!(wire.arguments.extra.is_empty());
    assert!(wire.arguments.provider_options.params.is_empty());
}

fn text_args(address: SocketAddr, model: &str) -> RequestMap {
    let base = format!("http://{address}/v1");
    let mut args = arguments(r#"{"prompt":"cat","api_key":"sk-test"}"#);
    args.insert("api_base".to_owned(), Json::Text(base));
    args.insert("model".to_owned(), Json::Text(model.to_owned()));
    args
}

fn prepared_wire(options: &str) -> TextCallWire {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    get_runtime()
        .block_on(text_options::prepare(arguments(options), &session))
        .unwrap()
}

mod text {
    use super::super::{ASYNC_TEXT_ATTEMPT, AttemptScope, Live, Sync, SyncAnswer, TextCompletion};
    use super::{
        AsyncAnswer, Duration, FixtureError, Json, LOCAL_MOCK, NativeRouterEndpoints, Python,
        SocketAddr, TEXT_REPLY, TextSession, arguments, assemble_endpoints, call_server, failure,
        from_assembled, get_runtime, prepared_wire, reply, rstest, serve,
    };
    use crate::moderation::convert::{NativeTextErrorPayload, TextCallWire, body as text_body};
    use crate::moderation::text::{TextAnswer, call};
    use crate::router_call::convert::NativeErrorPayload;
    use betterlite_sdk::router_completion::types::RouterStream as _;

    #[rstest]
    #[case::openai("openai/gpt-3.5-turbo-instruct")]
    #[case::together("together_ai/model")]
    #[case::inception("text-completion-inception/mercury-coder")]
    #[case::fireworks("fireworks_ai/llama-v3p1-8b-instruct")]
    fn stream_options_reach_provider(
        #[case] model: &str,
        #[values(false, true)] drop_params: bool,
        #[values("text_completion", "atext_completion")] name: &str,
    ) {
        let options =
            arguments(r#"{"stream_options":{"include_usage":false,"include_obfuscation":true}}"#);
        let mut args = arguments(&format!(
            r#"{{"model":"{model}","prompt":"cat","drop_params":{drop_params}}}"#
        ));
        args.extend(options.clone());
        let (result, _line, _head, body) = call_server(name, args, TEXT_REPLY);
        result.unwrap();
        let sent = arguments(&body);
        assert_eq!(sent.get("stream_options"), options.get("stream_options"));
    }

    #[rstest]
    #[case::inception("text-completion-inception/mercury-coder")]
    #[case::openai("openai/gpt-3.5-turbo-instruct")]
    #[case::fireworks("fireworks_ai/llama-v3p1-8b-instruct")]
    fn restored_limit_reaches_sdk(#[case] model: &str, #[values(false, true)] drop_params: bool) {
        let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
        let args = arguments(&format!(
            r#"{{"model":"{model}","prompt":"cat","api_key":"sk-test","api_base":"http://{}/v1","drop_params":{drop_params},"max_completion_tokens":5,"allowed_openai_params":["max_completion_tokens"]}}"#,
            server.address
        ));
        let error = failure("text_completion", args);
        assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
        let payload = NativeErrorPayload::from_generic_error(&error);
        assert_eq!(payload.kind, "InternalServerError");
        assert_eq!(payload.status_code, Some(500));
        assert!(payload.message.contains("max_completion_tokens"));
    }

    #[rstest]
    #[case::buffered("together_ai/model", r#"{"stream":false}"#)]
    #[case::together("together_ai/model", r#"{"stream":true}"#)]
    #[case::unprefixed(
        "gpt-3.5-turbo-instruct",
        r#"{"stream":true,"allowed_openai_params":["max_completion_tokens"]}"#
    )]
    fn async_keyword_timing(#[case] model: &str, #[case] options: &str) {
        let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
        let endpoints = text_endpoints("public", model, server.address).0;
        let mut args = arguments(options);
        let streamed = args.get("stream") == Some(&Json::Bool(true));
        args.extend(arguments(r#"{"max_completion_tokens":2}"#));
        args.insert(ASYNC_TEXT_ATTEMPT.to_owned(), Json::Bool(true));
        let scope = AttemptScope::default();
        let operation = TextCompletion("cat");
        let router = &endpoints.single;
        let result = get_runtime().block_on(router.async_call("public", operation, args, &scope));
        if !streamed {
            let error = result.err().unwrap();
            assert!(error.to_string().contains("max_completion_tokens"));
            assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
            return;
        }
        let AsyncAnswer::Stream(source) = result.unwrap() else {
            panic!("expected an unopened text stream")
        };
        let mut live = Live(source, endpoints.redactor);
        let error = get_runtime().block_on(live.next_chunk()).unwrap_err();
        let payload = NativeErrorPayload::from_router_error(&error);
        assert_eq!(payload.kind, "APIConnectionError");
        assert_eq!(payload.llm_provider.as_deref(), Some("openai"));
        assert_eq!(payload.model.as_deref(), Some(model));
        assert_eq!(payload.status_code, Some(500));
        assert!(payload.message.contains("max_completion_tokens"));
        assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
    }

    fn text_endpoints(group: &str, model: &str, address: SocketAddr) -> NativeRouterEndpoints {
        Python::initialize();
        let settings = format!(
            r#"{{"num_retries":0,"model_list":[{{"model_name":"{group}","litellm_params":{{"model":"{model}","api_base":"http://{address}/v1","api_key":"sk-test"}},"model_info":{{"id":"first"}}}}]}}"#
        );
        let (assembled, caches) = assemble_endpoints(&settings);
        let router = from_assembled(assembled, caches).unwrap();
        NativeRouterEndpoints::new(&router).unwrap()
    }

    #[rstest]
    fn blocking_router_keyword(#[values("read", "close", "assemble")] action: &str) {
        let server = serve(reply("200 OK", &[], TEXT_REPLY), Duration::ZERO).unwrap();
        let model = "together_ai/model";
        let endpoints = text_endpoints(model, model, server.address);
        let mut args = arguments(r#"{"stream":true,"max_completion_tokens":2}"#);
        if action == "assemble" {
            args.extend(arguments(r#"{"complete_response":true}"#));
        }
        let router = &endpoints.0.blocking;
        let pending = router.blocking_call(model, Sync::TextCompletion("cat"), args);
        let result = get_runtime().block_on(pending);
        assert!(matches!(server.finish(), Err(FixtureError::NoRequest)));
        if action == "assemble" {
            let Err(error) = result else {
                panic!("expected a failure while assembling the response")
            };
            assert!(error.to_string().contains("max_completion_tokens"));
            return;
        }
        let SyncAnswer::Stream(mut stream) = result.unwrap() else {
            panic!("expected a blocking stream")
        };
        assert_eq!(stream.model(), model);
        assert_eq!(stream.provider(), Some("together_ai"));
        let first = arguments(r#"{"model_id":"first"}"#);
        let hidden = stream.hidden_params();
        assert_eq!(hidden.get("model_id"), first.get("model_id"));
        if action == "close" {
            stream.close();
        } else {
            let error = stream.next_chunk().unwrap().unwrap_err();
            let payload = NativeErrorPayload::from_router_error(&error);
            assert_eq!(payload.kind, "InternalServerError");
            assert_eq!(payload.status_code, Some(500));
            assert!(payload.message.contains("max_completion_tokens"));
        }
        assert!(stream.next_chunk().is_none());
    }

    const INSTRUCT: &str = "text-completion-openai/gpt-3.5-turbo-instruct";
    const GPT: &str = "openai/gpt-3.5-turbo-instruct";
    const TOGETHER: &str = "together_ai/model";
    #[rstest]
    #[case::sync(TOGETHER, false, TOGETHER, "together_ai", "InternalServerError")]
    #[case::asynchronous(TOGETHER, true, TOGETHER, "openai", "APIConnectionError")]
    #[case::gpt(GPT, false, INSTRUCT, "openai", "InternalServerError")]
    #[case::async_gpt(GPT, true, GPT, "openai", "APIConnectionError")]
    fn standalone_stream_kind(
        #[case] model: &str,
        #[case] asynchronous: bool,
        #[case] expected: &str,
        #[case] provider: &str,
        #[case] kind: &str,
    ) {
        let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
        let wire: TextCallWire = serde_json::from_str(&format!(
            r#"{{"settings":{{"drop_params":true}},"arguments":{{"model":"{model}","acompletion":{asynchronous},"prompt":"cat","api_base":"http://127.0.0.1:1/v1","api_key":"sk-test","reasoning_effort":"low","max_completion_tokens":2,"stream":true,"allowed_openai_params":["max_completion_tokens"]}}}}"#
        )).unwrap();
        let answer = get_runtime().block_on(call(&session, wire)).unwrap();
        let TextAnswer::Failed { error } = answer else {
            panic!("expected a deferred stream failure")
        };
        assert_eq!(error.model.as_deref(), Some(expected));
        assert_eq!(error.llm_provider.as_deref(), Some(provider));
        assert_eq!(error.kind, kind);
        assert!(error.message.contains("max_completion_tokens"));
    }

    #[rstest]
    #[case::buffered(TEXT_REPLY)]
    #[case::provider_error("data: {\"error\":{\"message\":\"stream failed\"}}\n\n")]
    fn standalone_stream_reply(#[case] body: &str, #[values(true, false)] asynchronous: bool) {
        let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
        let server = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
        let stream = body != TEXT_REPLY;
        let drops = if stream { "[]" } else { r#"["stream"]"# };
        let wire = serde_json::from_str(&format!(
            r#"{{"arguments":{{"model":"{TOGETHER}","prompt":"cat","api_base":"http://{}/v1","api_key":"sk-test","stream":true,"acompletion":{asynchronous},"additional_drop_params":{drops}}}}}"#, server.address
        )).unwrap();
        let result = get_runtime().block_on(call(&session, wire));
        let sent = arguments(&server.finish().unwrap().body);
        assert_eq!(sent.get("stream"), stream.then_some(&Json::Bool(true)));
        let answer = result.unwrap();
        if stream {
            let TextAnswer::Failed { error } = answer else {
                panic!("missing stream error")
            };
            assert_eq!(error.kind, "InternalServerError");
            assert!(error.message.contains("stream failed"));
        } else {
            assert!(matches!(answer, TextAnswer::Text { response } if response.id == "cmpl-1"));
        }
    }

    #[tokio::test]
    async fn standalone_affinity_metadata() {
        let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
        let wire: TextCallWire = serde_json::from_str(
            r#"{"arguments":{"model":"text-completion-openai/gpt-3.5-turbo-instruct","prompt":"cat","api_base":"http://127.0.0.1:1/v1","api_key":"sk-test","max_completion_tokens":2,"headers":{"Authorization":"private-marker"},"provider_affinity_header":"x-session","metadata":{"session_id":"abc"},"caching":false}}"#
        ).unwrap();
        assert_eq!(format!("{:?}", wire.arguments), "TextArguments { .. }");
        let fields = text_body(&wire.arguments).unwrap();
        assert!(fields.contains_key("metadata"));
        assert!(!fields.contains_key("caching"));
        let error = call(&session, wire).await.err().unwrap();
        let payload = NativeTextErrorPayload::from_class(&error.0);
        assert_eq!(payload.kind, "UnsupportedParamsError");
        assert_eq!(payload.status_code, Some(400));
    }

    #[rstest]
    #[case::mock(r#"{"mock_response":"local","seed":2}"#, LOCAL_MOCK)]
    #[case::disabled(r#"{"mock_timeout":false}"#, "{}")]
    fn only_active_mocks_remain(#[case] options: &str, #[case] want: &str) {
        let wire = prepared_wire(options);
        assert_eq!(wire.arguments.extra, arguments(want));
    }

    #[test]
    fn drops_stream_flag() {
        let wire = prepared_wire(
            r#"{"model":"together_ai/model","stream":true,"additional_drop_params":["stream"]}"#,
        );
        assert_eq!(wire.arguments.stream, None);
        assert!(wire.arguments.provider_options.params.is_empty());
    }

    #[rstest]
    #[case::direct(r#"{"base_model":"Qwen/Qwen3.6-Plus"}"#)]
    #[case::info(r#"{"base_model":null,"model_info":{"base_model":"openai/gpt-oss-20b"}}"#)]
    fn endpoint_text_base_model(#[case] hint: &str) {
        let mut args =
            arguments(r#"{"model":"together_ai/other","prompt":"hi","reasoning_effort":"low"}"#);
        args.extend(arguments(hint));
        let (result, _line, _head, body) = call_server("atext_completion", args, TEXT_REPLY);
        result.unwrap();
        let sent = arguments(&body);
        assert_eq!(sent.get("model"), Some(&Json::Text("other".to_owned())));
        assert!(!sent.contains_key("reasoning_effort"));
        assert!(!sent.contains_key("base_model"));
    }
}

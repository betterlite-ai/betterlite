#![cfg(test)]

use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde_json::Value;

use crate::chat::{ChatRequest, RequestError};
use crate::embedding::{EmbeddingError, EmbeddingInput, EmbeddingRequest, EncodingFormat};

#[test]
fn a_null_disable_fallbacks_leaves_fallbacks_on() {
    let body = br#"{"model":"m","messages":[],"disable_fallbacks":null}"#;
    let request = ChatRequest::parse(body).unwrap();
    assert_ne!(request.disable_fallbacks, Some(true));
    let disabled = br#"{"model":"m","messages":[],"disable_fallbacks":true}"#;
    let disabled_request = ChatRequest::parse(disabled).unwrap();
    assert_eq!(disabled_request.disable_fallbacks, Some(true));
}

#[test]
fn the_category_fallback_overrides_are_read_and_never_forwarded() {
    let body = br#"{"model":"m","messages":[],"context_window_fallbacks":[{"gpt-4":["long-ctx"]}],"content_policy_fallbacks":[{"gpt-4":[{"model":"safe","messages":[]}]}]}"#;
    let request = ChatRequest::parse(body).unwrap();
    assert_eq!(
        serde_json::to_string(&request.context_window_fallbacks).unwrap(),
        r#"[{"gpt-4":["long-ctx"]}]"#
    );
    assert_eq!(
        serde_json::to_string(&request.content_policy_fallbacks).unwrap(),
        r#"[{"gpt-4":[{"model":"safe","messages":[]}]}]"#
    );
    let written = serde_json::to_string(&request).unwrap();
    assert!(!written.contains("context_window_fallbacks"));
    assert!(!written.contains("content_policy_fallbacks"));
    assert!(!written.contains("disable_fallbacks"));
}

#[test]
fn the_request_fallbacks_override_is_read_typed_and_never_forwarded() {
    let body = br#"{"model":"m","messages":[],"fallbacks":["a",{"b":["c"]}]}"#;
    let request = ChatRequest::parse(body).unwrap();
    assert_eq!(
        serde_json::to_string(&request.fallbacks).unwrap(),
        r#"["a",{"b":["c"]}]"#
    );
    assert!(
        !serde_json::to_string(&request)
            .unwrap()
            .contains("fallbacks")
    );
    let empty = ChatRequest::parse(br#"{"model":"m","messages":[],"fallbacks":[]}"#).unwrap();
    assert_eq!(empty.fallbacks, Some(Vec::new()));
    let absent = ChatRequest::parse(br#"{"model":"m","messages":[]}"#).unwrap();
    assert_eq!(absent.fallbacks, None);
    let wrong = ChatRequest::parse(br#"{"model":"m","messages":[],"fallbacks":"x"}"#).unwrap_err();
    assert!(matches!(wrong, RequestError::Body { .. }));
}

#[test]
fn a_request_api_key_is_accepted_and_returns_as_a_secret_string() {
    let (_request, parsed) =
        ChatRequest::parse_with_api_key(br#"{"model":"m","messages":[],"api_key":"sk-caller"}"#)
            .unwrap();
    let key = parsed.expect("the request key");
    assert_eq!(key.expose_secret(), "sk-caller");
    assert!(!format!("{key:?}").contains("sk-caller"));
    let (_absent, absent_key) =
        ChatRequest::parse_with_api_key(br#"{"model":"m","messages":[]}"#).unwrap();
    assert!(absent_key.is_none());
    let (_null, null_key) =
        ChatRequest::parse_with_api_key(br#"{"model":"m","messages":[],"api_key":null}"#).unwrap();
    assert!(null_key.is_none());
}

#[test]
fn the_request_api_key_never_stays_on_the_request() {
    let (request, _key) = ChatRequest::parse_with_api_key(
        br#"{"model":"m","messages":[],"api_key":"sk-caller","metadata":{"a":1}}"#,
    )
    .unwrap();
    let body = serde_json::to_string(&request).unwrap();
    assert!(!body.contains("sk-caller") && !body.contains("api_key"));
    assert!(body.contains("metadata"));
    assert!(!format!("{request:?}").contains("sk-caller"));
}

#[test]
fn a_plain_parse_still_refuses_a_request_api_key() {
    let error =
        ChatRequest::parse(br#"{"model":"m","messages":[],"api_key":"sk-caller"}"#).unwrap_err();
    assert!(matches!(&error, RequestError::Unsupported { name } if name == "api_key"));
    assert!(!error.to_string().contains("sk-caller"));
}

#[test]
fn a_non_string_api_key_is_refused_by_name() {
    let error =
        ChatRequest::parse_with_api_key(br#"{"model":"m","messages":[],"api_key":5}"#).unwrap_err();
    assert!(matches!(error, RequestError::FieldType { name } if name == "api_key"));
    assert!(error.to_string().contains("api_key"));
}
#[test]
fn a_tag_filtering_flag_is_consumed_and_never_forwarded() {
    let body = br#"{"model":"m","messages":[],"enable_tag_filtering":true}"#;
    let request = ChatRequest::parse(body).unwrap();
    let written = serde_json::to_string(&request).unwrap();
    assert!(!written.contains("enable_tag_filtering"), "{written}");
    let null = ChatRequest::parse(br#"{"model":"m","messages":[],"enable_tag_filtering":null}"#);
    null.unwrap();
}

#[test]
fn a_non_boolean_tag_filtering_flag_is_refused_by_name() {
    let error = ChatRequest::parse(br#"{"model":"m","messages":[],"enable_tag_filtering":"yes"}"#)
        .unwrap_err();
    assert!(matches!(&error, RequestError::FieldType { name } if *name == "enable_tag_filtering"));
    assert!(error.to_string().contains("enable_tag_filtering"));
}

#[test]
fn parse_with_api_key_consumes_the_tag_filtering_flag_too() {
    let (request, key) = ChatRequest::parse_with_api_key(
        br#"{"model":"m","messages":[],"api_key":"sk-caller","enable_tag_filtering":false}"#,
    )
    .unwrap();
    assert!(key.is_some());
    let written = serde_json::to_string(&request).unwrap();
    assert!(!written.contains("enable_tag_filtering"), "{written}");
}

#[rstest]
#[case("api_base")]
#[case("base_url")]
fn a_request_destination_stays_refused(#[case] name: &str) {
    let body = format!(r#"{{"model":"m","messages":[],"{name}":"https://caller.example/v1"}}"#);
    let error = ChatRequest::parse(body.as_bytes()).unwrap_err();
    assert!(matches!(error, RequestError::Unsupported { name: refused } if refused == name));
}

#[test]
fn extra_headers_stay_in_the_passthrough() {
    let body = br#"{"model":"m","messages":[],"extra_headers":{"x-trace":"1"}}"#;
    let request = ChatRequest::parse(body).unwrap();
    let stored = request
        .passthrough
        .get("extra_headers")
        .expect("the key stays in the passthrough");
    assert_eq!(
        stored.get("x-trace").and_then(|value| value.as_str()),
        Some("1")
    );
    let null = ChatRequest::parse(br#"{"model":"m","messages":[],"extra_headers":null}"#).unwrap();
    assert!(null.extra_headers().unwrap().is_none());
    assert!(null.supplied_headers().unwrap().is_none());
    let empty = ChatRequest::parse(br#"{"messages":[],"headers":{},"extra_headers":{}}"#).unwrap();
    assert!(
        empty
            .passthrough
            .get("headers")
            .is_some_and(Value::is_object)
    );
    assert!(empty.extra_headers().unwrap().unwrap().is_empty());
    assert!(empty.supplied_headers().unwrap().unwrap().is_empty());
    assert_non_object_headers_are_refused();
    let destination = ChatRequest::parse(
        br#"{"model":"m","messages":[],"api_base":"https://caller.example/v1"}"#,
    )
    .unwrap_err();
    assert!(matches!(&destination, RequestError::Unsupported { name } if name == "api_base"));
    assert_supplied_headers_merge();
}

#[rstest]
#[case::body(br#"{"messages":[],"headers":{"x-trace":42},"extra_headers":{"x-trace":"valid"}}"#)]
#[case::extra(br#"{"messages":[],"headers":{"x-trace":"valid"},"extra_headers":{"x-trace":42}}"#)]
fn both_parsers_reject_non_string_header_values(#[case] body: &[u8]) {
    let error = ChatRequest::parse(body).unwrap_err();
    assert!(matches!(error, RequestError::Body { .. }));
    let keyed_error = ChatRequest::parse_with_api_key(body).unwrap_err();
    assert!(matches!(keyed_error, RequestError::Body { .. }));
}

fn assert_non_object_headers_are_refused() {
    let number =
        ChatRequest::parse(br#"{"model":"m","messages":[],"extra_headers":5}"#).unwrap_err();
    assert!(matches!(number, RequestError::Body { .. }));
    let keyed = ChatRequest::parse_with_api_key(
        br#"{"model":"m","messages":[],"api_key":"sk","extra_headers":5}"#,
    )
    .unwrap_err();
    assert!(matches!(keyed, RequestError::Body { .. }));
    let body_headers =
        ChatRequest::parse(br#"{"model":"m","messages":[],"headers":5}"#).unwrap_err();
    assert!(matches!(body_headers, RequestError::Body { .. }));
    let keyed_headers = ChatRequest::parse_with_api_key(
        br#"{"model":"m","messages":[],"api_key":"sk","headers":5}"#,
    )
    .unwrap_err();
    assert!(matches!(keyed_headers, RequestError::Body { .. }));
}

fn assert_supplied_headers_merge() {
    let merged = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":{"x-shared":"from-headers","x-body":"body"},"extra_headers":{"x-shared":"from-extra","x-extra":"extra"}}"#,
    )
    .unwrap();
    let supplied = merged.supplied_headers().unwrap().expect("both maps merge");
    assert_eq!(
        supplied.get("x-shared").map(String::as_str),
        Some("from-extra")
    );
    assert_eq!(supplied.get("x-body").map(String::as_str), Some("body"));
    assert_eq!(supplied.get("x-extra").map(String::as_str), Some("extra"));
    let headers_only =
        ChatRequest::parse(br#"{"model":"m","messages":[],"headers":{"x-shared":"body"}}"#)
            .unwrap();
    assert_eq!(
        headers_only
            .supplied_headers()
            .unwrap()
            .and_then(|headers| headers.get("x-shared").cloned()),
        Some(String::from("body"))
    );
    let null_headers = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":null,"extra_headers":{"x":"1"}}"#,
    )
    .unwrap();
    assert_eq!(
        null_headers
            .supplied_headers()
            .unwrap()
            .and_then(|headers| headers.get("x").cloned()),
        Some(String::from("1"))
    );
}

#[test]
fn header_values_never_print_in_debug_but_stay_serialized_and_readable() {
    let body = r#"{"model":"m","messages":[],"headers":{"Authorization":"Bearer header-sentinel","X-Api-Key":"key-sentinel"},"extra_headers":{"Proxy-Authorization":"Basic proxy-sentinel","api-key":"api-sentinel"}}"#;
    let request = ChatRequest::parse(body.as_bytes()).unwrap();
    let printed = format!("{request:?}");
    assert!(printed.contains("ChatRequest"), "{printed}");
    assert!(!printed.contains("header-sentinel"), "{printed}");
    assert!(!printed.contains("key-sentinel"), "{printed}");
    assert!(!printed.contains("proxy-sentinel"), "{printed}");
    assert!(!printed.contains("api-sentinel"), "{printed}");
    let written = serde_json::to_string(&request).unwrap();
    assert!(written.contains("header-sentinel"));
    let supplied = request.supplied_headers().unwrap().unwrap();
    assert_eq!(
        supplied.get("Authorization").map(String::as_str),
        Some("Bearer header-sentinel")
    );
    assert_eq!(
        supplied.get("X-Api-Key").map(String::as_str),
        Some("key-sentinel")
    );
    assert_eq!(
        supplied.get("api-key").map(String::as_str),
        Some("api-sentinel")
    );
    let keyed = br#"{"model":"m","messages":[],"api_key":"caller-sentinel","extra_headers":{"Authorization":"Bearer extra-sentinel"}}"#;
    let (prepared, key) = ChatRequest::parse_with_api_key(keyed).unwrap();
    assert!(key.is_some());
    let shown = format!("{prepared:?}");
    assert!(!shown.contains("caller-sentinel") && !shown.contains("extra-sentinel"));
    let roundtrip = serde_json::to_string(&prepared).unwrap();
    assert!(!roundtrip.contains("caller-sentinel"));
    assert!(roundtrip.contains("extra-sentinel"));
}

#[test]
fn multi_entry_headers_serialize_as_ordered_objects() {
    let request = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":{"x-trace":"body","X-Trace":"extra"},"extra_headers":{"x-extra":"first","X-Extra":"second"}}"#,
    )
    .unwrap();
    let text = serde_json::to_string(&request).unwrap();
    assert!(
        text.contains(r#""headers":{"x-trace":"body","X-Trace":"extra"}"#),
        "{text}"
    );
    assert!(
        text.contains(r#""extra_headers":{"x-extra":"first","X-Extra":"second"}"#),
        "{text}"
    );
    let value = serde_json::to_value(&request).unwrap();
    assert!(value.get("headers").is_some_and(Value::is_object));
    assert!(value.get("extra_headers").is_some_and(Value::is_object));
}

#[test]
fn authenticated_replay_sorts_mixed_case_header_objects_as_deviation() {
    let mut request = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":{"x-trace":"body","X-Trace":"body-upper","x-shared":"old"},"extra_headers":{"x-trace":"extra","x-shared":"replacement","X-Trace":"extra-upper","x-extra":"one","X-Extra":"two"}}"#,
    )
    .unwrap();
    // replay.rs replaces the ordered header text with serde_json objects, and serde_json's map sorts keys
    request.passthrough.insert(
        String::from("headers"),
        serde_json::from_str::<Value>(
            r#"{"x-trace":"body","X-Trace":"body-upper","x-shared":"old"}"#,
        )
        .unwrap(),
    );
    request.passthrough.insert(
        String::from("extra_headers"),
        serde_json::from_str::<Value>(
            r#"{"x-trace":"extra","x-shared":"replacement","X-Trace":"extra-upper","x-extra":"one","X-Extra":"two"}"#,
        )
        .unwrap(),
    );
    let entries = request.supplied_header_entries().unwrap();
    assert_eq!(
        entries.into_iter().collect::<Vec<_>>(),
        vec![
            (String::from("X-Trace"), String::from("extra-upper")),
            (String::from("x-shared"), String::from("replacement")),
            (String::from("x-trace"), String::from("extra")),
            (String::from("X-Extra"), String::from("two")),
            (String::from("x-extra"), String::from("one")),
        ]
    );
}

#[test]
fn the_extra_headers_reader_keeps_only_the_extra_map() {
    let request = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-extra":"two","x-shared":"extra"}}"#,
    )
    .unwrap();
    let extra = request.extra_headers().unwrap().unwrap();
    assert!(!extra.contains_key("x-body"));
    assert_eq!(extra.get("x-shared").map(String::as_str), Some("extra"));
    let supplied = request.supplied_headers().unwrap().unwrap();
    assert_eq!(supplied.get("x-body").map(String::as_str), Some("one"));
}

#[test]
fn supplied_header_entries_keep_replacement_positions() {
    let replaced = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":{"x-trace":"old","X-Trace":"extra"},"extra_headers":{"x-trace":"replacement"}}"#,
    )
    .unwrap();
    assert_eq!(
        replaced
            .supplied_header_entries()
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![
            (String::from("x-trace"), String::from("replacement")),
            (String::from("X-Trace"), String::from("extra")),
        ]
    );
    let body_first = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":{"x-trace":"body"},"extra_headers":{"X-Trace":"extra"}}"#,
    )
    .unwrap();
    assert_eq!(
        body_first
            .supplied_header_entries()
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![
            (String::from("x-trace"), String::from("body")),
            (String::from("X-Trace"), String::from("extra")),
        ]
    );
}

#[test]
fn supplied_header_entries_append_new_names_and_ignore_absent_maps() {
    let extra_first = ChatRequest::parse(
        br#"{"model":"m","messages":[],"headers":{"X-Trace":"body"},"extra_headers":{"x-trace":"extra"}}"#,
    )
    .unwrap();
    assert_eq!(
        extra_first
            .supplied_header_entries()
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![
            (String::from("X-Trace"), String::from("body")),
            (String::from("x-trace"), String::from("extra")),
        ]
    );
    let absent = ChatRequest::parse(br#"{"model":"m","messages":[]}"#).unwrap();
    assert!(absent.supplied_header_entries().unwrap().is_empty());
}

#[test]
fn header_count_at_the_limit_parses_and_one_over_is_refused() {
    let entries = (0..super::MAX_SUPPLIED_HEADERS)
        .map(|index| format!(r#""h{index}":"v""#))
        .collect::<Vec<_>>();
    let at_limit = format!(
        r#"{{"model":"m","messages":[],"headers":{{{}}}}}"#,
        entries.join(",")
    );
    let _parsed = ChatRequest::parse(at_limit.as_bytes()).unwrap();
    let mut over = entries;
    over.push(String::from(r#""h-over":"v""#));
    let body = format!(
        r#"{{"model":"m","messages":[],"headers":{{{}}}}}"#,
        over.join(",")
    );
    let refused = ChatRequest::parse(body.as_bytes()).unwrap_err();
    assert!(matches!(refused, RequestError::Body { .. }));
    let keyed = format!(
        r#"{{"model":"m","messages":[],"api_key":"sk","headers":{{{}}}}}"#,
        over.join(",")
    );
    let refused_keyed = ChatRequest::parse_with_api_key(keyed.as_bytes()).unwrap_err();
    assert!(matches!(refused_keyed, RequestError::Body { .. }));
}

#[test]
fn header_bytes_at_the_limit_parse_and_one_over_is_refused() {
    let value = "a".repeat(super::MAX_SUPPLIED_HEADER_BYTES.saturating_sub(1));
    let at_limit = format!(r#"{{"model":"m","messages":[],"headers":{{"x":"{value}"}}}}"#);
    let _parsed = ChatRequest::parse(at_limit.as_bytes()).unwrap();
    let over_value = "a".repeat(super::MAX_SUPPLIED_HEADER_BYTES);
    let over = format!(r#"{{"model":"m","messages":[],"headers":{{"x":"{over_value}"}}}}"#);
    let refused = ChatRequest::parse(over.as_bytes()).unwrap_err();
    assert!(matches!(refused, RequestError::Body { .. }));
    let keyed =
        format!(r#"{{"model":"m","messages":[],"api_key":"sk","headers":{{"x":"{over_value}"}}}}"#);
    let refused_keyed = ChatRequest::parse_with_api_key(keyed.as_bytes()).unwrap_err();
    assert!(matches!(refused_keyed, RequestError::Body { .. }));
}

#[test]
fn credential_headers_include_subscription_keys_and_tokens_but_exclude_traces() {
    assert!(super::is_credential_header("ocp-apim-subscription-key"));
    assert!(super::is_credential_header("x-api-key"));
    assert!(super::is_credential_header("x-access-token"));
    assert!(super::is_credential_header("x-databricks-token"));
    assert!(super::is_credential_header("x-mcp-auth"));
    assert!(!super::is_credential_header("x-trace"));
}

#[test]
fn strips_router_settings_override() {
    let request =
        ChatRequest::parse(br#"{"messages":[],"router_settings_override":{},"keep":1}"#).unwrap();
    assert_eq!(request.passthrough.len(), 1);
    assert!(request.passthrough.contains_key("keep"));
}

fn embedding_passthrough(body: &str) -> IndexMap<String, Value> {
    serde_json::from_str(body).unwrap()
}

#[test]
fn an_embedding_passthrough_merges_both_maps_and_the_extra_map_wins() {
    let passthrough = embedding_passthrough(
        r#"{"headers":{"x-shared":"base","x-base":"1"},"extra_headers":{"x-shared":"extra","x-extra":"2"},"custom":3}"#,
    );
    let headers = super::passthrough_headers(&passthrough, None, [None, None]).unwrap();
    assert_eq!(headers.get("x-shared").map(String::as_str), Some("extra"));
    assert_eq!(headers.get("x-base").map(String::as_str), Some("1"));
    assert_eq!(headers.get("x-extra").map(String::as_str), Some("2"));
    assert_eq!(headers.len(), 3);
}

#[rstest]
#[case::absent(r#"{"custom":3}"#)]
#[case::both_null(r#"{"headers":null,"extra_headers":null}"#)]
fn an_embedding_passthrough_without_maps_has_no_headers(#[case] body: &str) {
    let passthrough = embedding_passthrough(body);
    assert!(
        super::passthrough_headers(&passthrough, None, [None, None])
            .unwrap()
            .is_empty()
    );
}

#[rstest]
#[case::not_text(r#"{"extra_headers":{"x":1}}"#)]
#[case::not_a_map(r#"{"headers":"x"}"#)]
fn an_embedding_passthrough_refuses_malformed_maps(#[case] body: &str) {
    let passthrough = embedding_passthrough(body);
    super::passthrough_headers(&passthrough, None, [None, None]).unwrap_err();
}

#[test]
fn an_embedding_passthrough_keeps_the_chat_size_limit() {
    let entries: IndexMap<String, String> = (0..1025_u32)
        .map(|index| (format!("x-{index}"), String::from("v")))
        .collect();
    let mut passthrough = IndexMap::new();
    passthrough.insert(
        String::from("extra_headers"),
        serde_json::to_value(entries).unwrap(),
    );
    super::passthrough_headers(&passthrough, None, [None, None]).unwrap_err();
}

#[rstest]
#[case::none(r#""none""#, None, Some("none"))]
#[case::other_text(r#""uint8""#, None, Some("uint8"))]
#[case::empty(r#""""#, None, Some(""))]
#[case::float(r#""float""#, Some(EncodingFormat::Float), None)]
#[case::base64(r#""base64""#, Some(EncodingFormat::Base64), None)]
#[case::null("null", None, None)]
fn a_client_format_other_than_float_or_base64_waits_in_the_passthrough(
    #[case] format: &str,
    #[case] typed: Option<EncodingFormat>,
    #[case] text: Option<&str>,
) {
    let body = format!(r#"{{"model":"m","input":"hi","encoding_format":{format}}}"#);
    let request = super::embedding_request(body.as_bytes()).unwrap();
    assert_eq!(request.encoding_format, typed);
    let kept = request.passthrough.get("encoding_format");
    assert_eq!(kept.and_then(Value::as_str), text);
    assert_eq!(request.input, EmbeddingInput::Text(String::from("hi")));
    assert_eq!(request.model.as_deref(), Some("m"));
}

#[test]
fn embedding_debug_never_shows_incoming_credentials() {
    let body = br#"{"input":"a","azure_ad_token":"call-token","headers":{"Authorization":"Bearer client-secret"},"api_key":"key-value"}"#;
    let request = EmbeddingRequest::parse(body).unwrap();
    let printed = format!("{request:?}");
    assert!(printed.contains("headers"));
    assert!(!printed.contains("client-secret"));
    assert!(!printed.contains("key-value"));
    assert!(!printed.contains("call-token"));
}

#[test]
fn an_absent_client_format_stays_absent() {
    let request = super::embedding_request(br#"{"input":"hi","custom":1}"#).unwrap();
    assert_eq!(request.encoding_format, None);
    assert_eq!(request.passthrough.keys().collect::<Vec<_>>(), ["custom"]);
}

#[rstest]
#[case::number("3")]
#[case::list(r#"["float"]"#)]
fn a_client_format_of_the_wrong_type_is_refused(#[case] format: &str) {
    let body = format!(r#"{{"input":"hi","encoding_format":{format}}}"#);
    super::embedding_request(body.as_bytes()).unwrap_err();
}

#[test]
fn the_embedding_parser_keeps_a_client_format_text_and_its_mock_check() {
    let parsed = EmbeddingRequest::parse(br#"{"input":"hi","encoding_format":"none"}"#).unwrap();
    assert_eq!(
        parsed
            .passthrough
            .get("encoding_format")
            .and_then(Value::as_str),
        Some("none")
    );
    let mocked = EmbeddingRequest::parse(br#"{"input":"hi","mock_delay":1}"#);
    assert!(matches!(mocked, Err(EmbeddingError::Unsupported { name }) if name == "mock_delay"));
}

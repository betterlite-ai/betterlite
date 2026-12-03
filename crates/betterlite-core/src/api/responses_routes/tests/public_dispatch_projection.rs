use std::collections::BTreeMap;

use betterlite_models::controls::json_value::JsonValue;
use indexmap::IndexMap;

use super::super::public_dispatch::{
    PublicChoice, PublicDecline, PublicDispatch, PublicProjection, PublicSignature, public_context,
    public_request,
};

fn text(value: &str) -> JsonValue {
    JsonValue::Text(value.to_owned())
}

fn number(value: i64) -> JsonValue {
    JsonValue::Number(serde_json::Number::from(value))
}

fn keyword_map(pairs: Vec<(&str, JsonValue)>) -> BTreeMap<String, JsonValue> {
    pairs
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

fn project(
    signature: PublicSignature,
    args: &[JsonValue],
    keyword: &BTreeMap<String, JsonValue>,
) -> PublicProjection {
    match public_request(signature, args, keyword) {
        Ok(projected) => projected,
        Err(decline) => panic!("the call should project: {decline:?}"),
    }
}

#[test]
fn binds_positional_and_keyword_fields() {
    let args = [text("hello")];
    let keyword = keyword_map(vec![
        ("model", text("gpt-4o")),
        ("store", JsonValue::Bool(true)),
    ]);
    let projected = project(PublicSignature::Sync, &args, &keyword);
    assert_eq!(projected.connection.model, "gpt-4o");
    assert_eq!(projected.parameters.get("input"), Some(&text("hello")));
    assert_eq!(projected.parameters.get("model"), Some(&text("gpt-4o")));
    assert_eq!(
        projected.parameters.get("store"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        projected.parameters.get("temperature"),
        Some(&JsonValue::Null)
    );
    assert_eq!(projected.parameters.len(), 29);
    assert!(projected.kwargs.is_empty());
}

#[test]
fn missing_required_parameters_decline() {
    let missing_input = keyword_map(vec![("model", text("gpt-4o"))]);
    assert_eq!(
        public_request(PublicSignature::Sync, &[], &missing_input).unwrap_err(),
        PublicDecline::Binding
    );
    let missing_model = keyword_map(vec![("input", text("hello"))]);
    assert_eq!(
        public_request(PublicSignature::Sync, &[], &missing_model).unwrap_err(),
        PublicDecline::Binding
    );
    assert_eq!(
        public_request(
            PublicSignature::Sync,
            &vec![text("x"); 30],
            &BTreeMap::new()
        )
        .unwrap_err(),
        PublicDecline::Binding
    );
    let duplicate = keyword_map(vec![("input", text("again")), ("model", text("gpt-4o"))]);
    assert_eq!(
        public_request(PublicSignature::Sync, &[text("hello")], &duplicate).unwrap_err(),
        PublicDecline::Binding
    );
}

#[test]
fn non_string_model_declines() {
    let keyword = keyword_map(vec![("input", text("hello")), ("model", number(4))]);
    assert_eq!(
        public_request(PublicSignature::Sync, &[], &keyword).unwrap_err(),
        PublicDecline::Model
    );
}

#[test]
fn stream_projects_only_true_and_false() {
    let mut keyword = keyword_map(vec![("input", text("hello")), ("model", text("gpt-4o"))]);
    keyword.insert(String::from("stream"), number(1));
    let integer_stream = project(PublicSignature::Sync, &[], &keyword);
    assert_eq!(integer_stream.connection.stream, None);
    assert_eq!(integer_stream.create_call().unwrap().stream, None);
    keyword.insert(String::from("stream"), JsonValue::Bool(true));
    let true_stream = project(PublicSignature::Sync, &[], &keyword);
    assert_eq!(true_stream.connection.stream, Some(true));
    assert_eq!(true_stream.create_call().unwrap().stream, Some(true));
    keyword.insert(String::from("stream"), JsonValue::Bool(false));
    let false_stream = project(PublicSignature::Sync, &[], &keyword);
    assert_eq!(false_stream.connection.stream, Some(false));
    assert_eq!(false_stream.create_call().unwrap().stream, Some(false));
}

#[test]
fn api_key_and_base_follow_dispatch_precedence() {
    let mut keyword = keyword_map(vec![
        ("input", text("hello")),
        ("model", text("gpt-4o")),
        ("api_key", number(7)),
        ("api_base", text("")),
        ("base_url", text("http://fallback")),
    ]);
    let fallback = project(PublicSignature::Sync, &[], &keyword);
    assert!(fallback.connection.api_key.is_none());
    assert_eq!(
        fallback.connection.api_base.as_deref(),
        Some("http://fallback")
    );
    keyword.insert(String::from("api_base"), text("http://direct"));
    let direct = project(PublicSignature::Sync, &[], &keyword);
    assert_eq!(direct.connection.api_base.as_deref(), Some("http://direct"));
    keyword.insert(String::from("api_base"), text(""));
    keyword.insert(String::from("base_url"), text(""));
    let empty = project(PublicSignature::Sync, &[], &keyword);
    assert_eq!(empty.connection.api_base.as_deref(), Some(""));
    keyword.insert(String::from("api_key"), text("sk-test"));
    let keyed = project(PublicSignature::Sync, &[], &keyword);
    assert!(keyed.connection.api_key.is_some());
}

#[test]
fn extra_headers_keep_string_mappings() {
    let mut mapping = IndexMap::new();
    mapping.insert(String::from("x-trace"), text("abc"));
    let keyword = keyword_map(vec![
        ("input", text("hello")),
        ("model", text("gpt-4o")),
        ("extra_headers", JsonValue::Object(mapping)),
    ]);
    let projected = project(PublicSignature::Sync, &[], &keyword);
    let Some(headers) = projected.connection.extra_headers else {
        panic!("a mapping should survive the projection");
    };
    assert_eq!(headers.get("x-trace").map(String::as_str), Some("abc"));
    let not_mapping = keyword_map(vec![
        ("input", text("hello")),
        ("model", text("gpt-4o")),
        ("extra_headers", text("x-trace: abc")),
    ]);
    let projected = project(PublicSignature::Sync, &[], &not_mapping);
    assert!(projected.connection.extra_headers.is_none());
    assert!(projected.create_call().unwrap().extra_headers.is_none());
    let mut numbers = IndexMap::new();
    numbers.insert(String::from("x-trace"), number(1));
    let bad_values = keyword_map(vec![
        ("input", text("hello")),
        ("model", text("gpt-4o")),
        ("extra_headers", JsonValue::Object(numbers)),
    ]);
    assert_eq!(
        public_request(PublicSignature::Sync, &[], &bad_values).unwrap_err(),
        PublicDecline::Request
    );
}

#[test]
fn parameters_exclude_kwargs_which_keep_extras() {
    let keyword = keyword_map(vec![
        ("input", text("hello")),
        ("model", text("gpt-4o")),
        ("api_key", text("sk-test")),
        ("aresponses", number(1)),
        ("allowed_openai_params", JsonValue::Array(Vec::new())),
    ]);
    let sync = project(PublicSignature::Sync, &[], &keyword);
    assert_eq!(sync.parameters.len(), 29);
    assert!(sync.parameters.contains_key("allowed_openai_params"));
    assert!(!sync.parameters.contains_key("api_key"));
    assert_eq!(sync.kwargs.len(), 2);
    assert_eq!(sync.kwargs.get("api_key"), Some(&text("sk-test")));
    let asynchronous = project(PublicSignature::Async, &[], &keyword);
    assert_eq!(asynchronous.parameters.len(), 28);
    assert!(
        !asynchronous
            .parameters
            .contains_key("allowed_openai_params")
    );
    assert!(asynchronous.kwargs.contains_key("allowed_openai_params"));
    assert_eq!(asynchronous.kwargs.len(), 3);
}

#[test]
fn sync_bypass_requires_exact_true() {
    let mut keyword = keyword_map(vec![
        ("input", text("hello")),
        ("model", text("gpt-4o")),
        ("aresponses", JsonValue::Bool(true)),
    ]);
    let sync = PublicDispatch::sync();
    assert!(matches!(sync.call(&[], &keyword), PublicChoice::Python));
    keyword.insert(String::from("aresponses"), number(1));
    assert!(matches!(sync.call(&[], &keyword), PublicChoice::Native(_)));
    keyword.insert(String::from("aresponses"), JsonValue::Bool(true));
    let asynchronous = PublicDispatch::asynchronous();
    assert!(matches!(
        asynchronous.call(&[], &keyword),
        PublicChoice::Native(_)
    ));
    assert!(matches!(
        sync.call(&[], &BTreeMap::new()),
        PublicChoice::Python
    ));
}

#[test]
fn context_names_the_declared_provider_and_model() {
    let keyword = keyword_map(vec![
        ("input", text("hello")),
        ("model", text("hosted_vllm/test-responses")),
        ("custom_llm_provider", text("hosted_vllm")),
    ]);
    let projected = project(PublicSignature::Sync, &[], &keyword);
    let context = public_context(&projected);
    assert_eq!(context.route, "responses");
    assert_eq!(context.provider.as_deref(), Some("hosted_vllm"));
    assert_eq!(context.model, "hosted_vllm/test-responses");
}

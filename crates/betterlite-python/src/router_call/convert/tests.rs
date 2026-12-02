#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_error::error::details::RateLimitDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::RouterError;
use serde_json::Number;

use super::{
    ConvertError, NativeErrorPayload, boolean_field, encode, integer_field, list_field,
    number_field, object_field, parse_json, request_map, text_field,
};
use crate::router_call::settings;

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

fn number(value: i64) -> Json {
    Json::Number(Number::from(value))
}

fn context(message: &str, model: Option<&str>, provider: Option<&str>) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: model.map(str::to_owned),
        provider: provider.map(str::to_owned),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

fn rate_limited() -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: ErrorContext {
            max_retries: Some(2_u32),
            ..context("rate limited", Some("gpt-4o"), Some("openai"))
        },
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::from([(String::from("retry-after"), String::from("5"))]),
    }))
}

// Router.__init__'s defaults: simple-shuffle, 2 retries, 5 seconds of cooldown, 3 allowed fails.
#[test]
fn settings_defaults_follow_litellm() {
    let config = settings::parse("{}").unwrap();
    assert!(config.deployments.is_empty());
    assert_eq!(config.routing_strategy.wire_name(), "simple-shuffle");
    assert_eq!(config.num_retries, 2_i64);
    assert_eq!(config.cooldown_time, 5.0_f64);
    assert!(!config.settings.cache_responses);
    assert_eq!(config.settings.default_priority, None);
    assert!(!config.settings.expose_router_debug_in_errors);
    assert_eq!(config.settings.fallbacks, Json::Null);
    assert_eq!(config.settings.context_window_fallbacks, Json::Null);
    assert_eq!(config.settings.content_policy_fallbacks, Json::Null);
    assert_eq!(config.retry_policy, None);
    assert_eq!(
        config.settings.default_litellm_params,
        JsonObject::from([
            (String::from("timeout"), Json::Null),
            (String::from("max_retries"), number(0)),
            (
                String::from("metadata"),
                Json::Object(JsonObject::from([(
                    String::from("caching_groups"),
                    Json::Null,
                )])),
            ),
        ])
    );
}

#[test]
fn settings_every_known_key_is_read() {
    let config = settings::parse(
        r#"{
            "model_list": [{
                "model_name": "gpt-group",
                "litellm_params": {"model": "openai/gpt-4o"},
                "model_info": {"id": "dep-1"}
            }],
            "routing_strategy": "least-busy",
            "num_retries": 4,
            "retry_policy": {"BadRequestErrorRetries": 2},
            "fallbacks": [{"gpt-group": ["backup"]}],
            "context_window_fallbacks": [{"gpt-group": ["claude"]}],
            "content_policy_fallbacks": [{"gpt-group": ["safe"]}],
            "cache_responses": true,
            "default_priority": 7,
            "default_litellm_params": {"max_retries": 1},
            "expose_router_debug_in_errors": true,
            "timeout": 12,
            "cooldown_time": 9.5
        }"#,
    )
    .unwrap();
    assert_eq!(config.deployments.len(), 1);
    assert_eq!(config.deployments[0].model_name, "gpt-group");
    assert_eq!(config.deployments[0].id(), Some("dep-1"));
    assert_eq!(
        config.deployments[0].litellm_params.get("model"),
        Some(&Json::Text(String::from("openai/gpt-4o")))
    );
    assert_eq!(config.routing_strategy.wire_name(), "least-busy");
    assert_eq!(config.num_retries, 4_i64);
    assert_eq!(config.cooldown_time, 9.5_f64);
    assert_eq!(
        config.retry_policy,
        Some(RetryPolicy {
            bad_request: Some(2_i64),
            ..RetryPolicy::default()
        })
    );
    assert_eq!(
        config.settings.fallbacks,
        parse_json(r#"[{"gpt-group": ["backup"]}]"#).unwrap()
    );
    assert_eq!(
        config.settings.context_window_fallbacks,
        parse_json(r#"[{"gpt-group": ["claude"]}]"#).unwrap()
    );
    assert_eq!(
        config.settings.content_policy_fallbacks,
        parse_json(r#"[{"gpt-group": ["safe"]}]"#).unwrap()
    );
    assert!(config.settings.cache_responses);
    assert_eq!(config.settings.default_priority, Some(7_i64));
    assert!(config.settings.expose_router_debug_in_errors);
    assert_eq!(
        config.settings.default_litellm_params,
        JsonObject::from([
            (String::from("max_retries"), number(1)),
            (String::from("timeout"), number(12)),
            (
                String::from("metadata"),
                Json::Object(JsonObject::from([(
                    String::from("caching_groups"),
                    Json::Null,
                )])),
            ),
        ])
    );
}

#[test]
fn settings_unknown_key_is_refused_by_name() {
    let error = settings::parse(r#"{"custom_routing_strategy": 1}"#).unwrap_err();
    assert!(
        matches!(error, ConvertError::UnknownSetting(_)),
        "the error is not an unknown setting: {error}"
    );
    if let ConvertError::UnknownSetting(key) = &error {
        assert_eq!(key, "custom_routing_strategy");
    }
    assert!(error.to_string().contains("custom_routing_strategy"));
}

#[test]
fn settings_text_must_be_an_object() {
    let error = settings::parse("[1]").unwrap_err();
    assert!(
        matches!(error, ConvertError::Field { .. }),
        "the error is not a field error: {error}"
    );
    if let ConvertError::Field { field, expected } = &error {
        assert_eq!(*field, "the settings");
        assert_eq!(*expected, "a JSON object");
    }
    assert!(matches!(
        settings::parse("{"),
        Err(ConvertError::Json { .. })
    ));
}

#[test]
fn settings_wrongly_typed_values_name_the_field() {
    let cases = [
        ("num_retries", "1.5"),
        ("num_retries", "\"2\""),
        ("cache_responses", "1"),
        ("expose_router_debug_in_errors", "\"yes\""),
        ("cooldown_time", "\"5\""),
        ("default_priority", "false"),
        ("allowed_fails", "[]"),
        ("routing_strategy", "3"),
        ("model_list", "{}"),
        ("fallbacks", "{}"),
        ("context_window_fallbacks", "1"),
        ("content_policy_fallbacks", "true"),
        ("default_litellm_params", "[]"),
        ("retry_policy", "\"x\""),
        ("timeout", "false"),
    ];
    for (key, value) in cases {
        let text = format!("{{\"{key}\": {value}}}");
        let error = settings::parse(&text).unwrap_err();
        assert!(
            matches!(error, ConvertError::Field { .. }),
            "the error for {key} is not a field error: {error}"
        );
        if let ConvertError::Field { field, .. } = &error {
            assert_eq!(*field, key);
        }
    }
}

#[test]
fn settings_invalid_routing_strategy_is_refused() {
    let error = settings::parse(r#"{"routing_strategy": "least-busy2"}"#).unwrap_err();
    assert!(
        matches!(error, ConvertError::Settings(_)),
        "the error is not a settings error: {error}"
    );
    if let ConvertError::Settings(message) = &error {
        assert!(message.contains("least-busy2"));
    }
}

// validate_fallbacks runs for the regular and content-policy lists, never for the context-window one.
#[test]
fn settings_fallbacks_are_validated() {
    assert!(matches!(
        settings::parse(r#"{"fallbacks": [{}]}"#),
        Err(ConvertError::Settings(_))
    ));
    assert!(matches!(
        settings::parse(r#"{"content_policy_fallbacks": [{}]}"#),
        Err(ConvertError::Settings(_))
    ));
    let config = settings::parse(r#"{"context_window_fallbacks": [{}]}"#).unwrap();
    assert_eq!(
        config.settings.context_window_fallbacks,
        Json::List(vec![Json::Object(JsonObject::new())])
    );
    let config = settings::parse(r#"{"fallbacks": [{"a": ["b"]}, {"c": ["d"]}]}"#).unwrap();
    assert_eq!(
        config.settings.fallbacks,
        parse_json(r#"[{"a": ["b"]}, {"c": ["d"]}]"#).unwrap()
    );
}

// Router.__init__: default_litellm_params = params or {}, then setdefault timeout, max_retries and metadata.
#[test]
fn settings_default_litellm_params_keep_caller_values() {
    let config = settings::parse(
        r#"{
            "default_litellm_params": {"timeout": 9, "max_retries": 7, "metadata": {"x": 1}},
            "timeout": 30
        }"#,
    )
    .unwrap();
    assert_eq!(
        config.settings.default_litellm_params,
        JsonObject::from([
            (String::from("timeout"), number(9)),
            (String::from("max_retries"), number(7)),
            (
                String::from("metadata"),
                Json::Object(JsonObject::from([
                    (String::from("x"), number(1)),
                    (String::from("caching_groups"), Json::Null),
                ])),
            ),
        ])
    );
}

#[test]
fn settings_default_litellm_params_null_metadata_takes_the_default() {
    let config = settings::parse(r#"{"default_litellm_params": {"metadata": null}}"#).unwrap();
    assert_eq!(
        config.settings.default_litellm_params.get("metadata"),
        Some(&Json::Object(JsonObject::from([(
            String::from("caching_groups"),
            Json::Null,
        )])))
    );
}

#[test]
fn settings_default_litellm_params_metadata_must_be_an_object() {
    let error = settings::parse(r#"{"default_litellm_params": {"metadata": 1}}"#).unwrap_err();
    assert!(
        matches!(error, ConvertError::Field { .. }),
        "the error is not a field error: {error}"
    );
    if let ConvertError::Field { field, .. } = &error {
        assert_eq!(*field, "default_litellm_params.metadata");
    }
}

#[test]
fn settings_retry_policy_reads_every_named_field() {
    let config = settings::parse(
        r#"{
            "retry_policy": {
                "BadRequestErrorRetries": 1,
                "AuthenticationErrorRetries": 2,
                "TimeoutErrorRetries": 3,
                "RateLimitErrorRetries": 4,
                "ContentPolicyViolationErrorRetries": 5,
                "InternalServerErrorRetries": 6,
                "ServiceUnavailableErrorRetries": 7,
                "NotFoundErrorRetries": 8,
                "DefaultRetries": 9
            }
        }"#,
    )
    .unwrap();
    assert_eq!(
        config.retry_policy,
        Some(RetryPolicy {
            bad_request: Some(1_i64),
            authentication: Some(2_i64),
            timeout: Some(3_i64),
            rate_limit: Some(4_i64),
            content_policy: Some(5_i64),
            internal_server: Some(6_i64),
            service_unavailable: Some(7_i64),
            not_found: Some(8_i64),
            fallback: Some(9_i64),
        })
    );
}

#[test]
fn settings_retry_policy_ignores_unknown_keys_and_null_clears() {
    let config = settings::parse(
        r#"{"retry_policy": {"UnknownErrorRetries": 4, "RateLimitErrorRetries": null}}"#,
    )
    .unwrap();
    assert_eq!(config.retry_policy, Some(RetryPolicy::default()));
}

#[test]
fn settings_retry_policy_non_integer_names_the_key() {
    let error = settings::parse(r#"{"retry_policy": {"TimeoutErrorRetries": "2"}}"#).unwrap_err();
    assert!(
        matches!(error, ConvertError::Settings(_)),
        "the error is not a settings error: {error}"
    );
    if let ConvertError::Settings(message) = &error {
        assert!(message.contains("retry_policy.TimeoutErrorRetries"));
    }
}

#[test]
fn settings_model_list_entries_become_deployments() {
    let config = settings::parse(
        r#"{
            "model_list": [
                {
                    "model_name": "gpt-group",
                    "litellm_params": {"model": "openai/gpt-4o"},
                    "model_info": {"id": "dep-1"},
                    "tag": "first"
                },
                {"model_name": "claude-group", "litellm_params": {"model": "anthropic/claude"}}
            ]
        }"#,
    )
    .unwrap();
    assert_eq!(config.deployments.len(), 2);
    assert_eq!(config.deployments[0].id(), Some("dep-1"));
    assert_eq!(
        config.deployments[0].extra.get("tag"),
        Some(&Json::Text(String::from("first")))
    );
    assert_eq!(
        config.deployments[0].model_info.get("db_model"),
        Some(&Json::Bool(false))
    );
    let second = config.deployments[1].id().unwrap();
    assert!(!second.is_empty());
}

#[test]
fn settings_model_list_entries_must_be_complete() {
    for text in [
        r#"{"model_list": [1]}"#,
        r#"{"model_list": [{"litellm_params": {"model": "openai/gpt-4o"}}]}"#,
        r#"{"model_list": [{"model_name": "g"}]}"#,
    ] {
        assert!(matches!(
            settings::parse(text),
            Err(ConvertError::Field { .. })
        ));
    }
}

#[test]
fn request_text_must_be_a_json_object() {
    assert!(matches!(request_map("{"), Err(ConvertError::Json { .. })));
    let error = request_map("[1]").unwrap_err();
    assert!(
        matches!(error, ConvertError::Field { .. }),
        "the error is not a field error: {error}"
    );
    if let ConvertError::Field { field, expected } = &error {
        assert_eq!(*field, "request");
        assert_eq!(*expected, "a JSON object");
    }
}

#[test]
fn request_absent_and_null_fields_take_the_default() {
    let fields = object(
        r#"{
            "text": null,
            "flag": null,
            "count": null,
            "ratio": null,
            "items": null,
            "nested": null
        }"#,
    );
    assert_eq!(text_field(&fields, "text").unwrap(), None);
    assert_eq!(boolean_field(&fields, "flag").unwrap(), None);
    assert_eq!(integer_field(&fields, "count").unwrap(), None);
    assert_eq!(number_field(&fields, "ratio").unwrap(), None);
    assert_eq!(list_field(&fields, "items").unwrap(), None);
    assert_eq!(object_field(&fields, "nested").unwrap(), None);
    assert_eq!(text_field(&fields, "absent").unwrap(), None);
    assert_eq!(boolean_field(&fields, "absent").unwrap(), None);
    assert_eq!(integer_field(&fields, "absent").unwrap(), None);
    assert_eq!(number_field(&fields, "absent").unwrap(), None);
    assert_eq!(list_field(&fields, "absent").unwrap(), None);
    assert_eq!(object_field(&fields, "absent").unwrap(), None);
}

#[test]
fn request_text_field_reads_text_and_refuses_other_types() {
    assert_eq!(
        text_field(&object(r#"{"text": "hi"}"#), "text").unwrap(),
        Some(String::from("hi"))
    );
    for value in ["true", "1", "[]", "{}"] {
        let text = format!("{{\"text\": {value}}}");
        let error = text_field(&object(&text), "text").unwrap_err();
        assert!(matches!(error, ConvertError::Field { field: "text", .. }));
    }
}

#[test]
fn request_boolean_field_reads_flags_only() {
    assert_eq!(
        boolean_field(&object(r#"{"flag": true}"#), "flag").unwrap(),
        Some(true)
    );
    assert_eq!(
        boolean_field(&object(r#"{"flag": false}"#), "flag").unwrap(),
        Some(false)
    );
    for value in ["1", "\"true\"", "[]", "{}"] {
        let text = format!("{{\"flag\": {value}}}");
        let error = boolean_field(&object(&text), "flag").unwrap_err();
        assert!(matches!(error, ConvertError::Field { field: "flag", .. }));
    }
}

#[test]
fn request_integer_field_requires_a_whole_number() {
    assert_eq!(
        integer_field(&object(r#"{"count": 3}"#), "count").unwrap(),
        Some(3_i64)
    );
    for value in ["1.5", "\"3\"", "true", "[]", "{}"] {
        let text = format!("{{\"count\": {value}}}");
        let error = integer_field(&object(&text), "count").unwrap_err();
        assert!(matches!(error, ConvertError::Field { field: "count", .. }));
    }
}

#[test]
fn request_number_field_accepts_integers_and_floats() {
    assert_eq!(
        number_field(&object(r#"{"ratio": 3}"#), "ratio").unwrap(),
        Some(3.0_f64)
    );
    assert_eq!(
        number_field(&object(r#"{"ratio": 2.5}"#), "ratio").unwrap(),
        Some(2.5_f64)
    );
    for value in ["\"3\"", "true", "[]", "{}"] {
        let text = format!("{{\"ratio\": {value}}}");
        let error = number_field(&object(&text), "ratio").unwrap_err();
        assert!(matches!(error, ConvertError::Field { field: "ratio", .. }));
    }
}

#[test]
fn request_list_and_object_fields_round_trip() {
    let fields = object(r#"{"items": [1, "two"], "nested": {"a": false}}"#);
    assert_eq!(
        list_field(&fields, "items").unwrap(),
        Some(vec![number(1), Json::Text(String::from("two"))])
    );
    assert_eq!(
        object_field(&fields, "nested").unwrap(),
        Some(object(r#"{"a": false}"#))
    );
    for value in ["1", "\"x\"", "true"] {
        let text = format!("{{\"items\": {value}}}");
        assert!(matches!(
            list_field(&object(&text), "items"),
            Err(ConvertError::Field { field: "items", .. })
        ));
        assert!(matches!(
            object_field(&object(&text), "nested"),
            Err(ConvertError::Field {
                field: "nested",
                ..
            })
        ));
    }
}

#[test]
fn request_encode_writes_json() {
    let value = parse_json(r#"{"a": [1, 2]}"#).unwrap();
    assert_eq!(encode(&value).unwrap(), r#"{"a":[1,2]}"#);
}

#[test]
fn error_router_error_uses_the_original_class_and_retry_count() {
    let mut error = RouterError::from(plain_error("outer"));
    error.original = Some(Box::new(plain_error("inner")));
    error.num_retries = Some(3_i64);
    let payload = NativeErrorPayload::from_router_error(&error);
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.message, "inner");
    assert_eq!(payload.num_retries, Some(3_i64));
    assert_eq!(payload.status_code, None);
}

#[test]
fn error_router_error_without_an_original_uses_the_class() {
    let mut error = RouterError::from(rate_limited());
    error.num_retries = Some(1_i64);
    let payload = NativeErrorPayload::from_router_error(&error);
    assert_eq!(payload.kind, "RateLimitError");
    assert_eq!(payload.message, "rate limited");
    assert_eq!(payload.status_code, Some(429_u16));
    assert_eq!(payload.llm_provider.as_deref(), Some("openai"));
    assert_eq!(payload.model.as_deref(), Some("gpt-4o"));
    assert_eq!(
        payload.headers.get("retry-after").map(String::as_str),
        Some("5")
    );
    assert_eq!(payload.num_retries, Some(1_i64));
    assert_eq!(payload.max_retries, Some(2_i64));
}

#[test]
fn error_generic_unknown_call_type_is_a_value_error_naming_it() {
    let payload = NativeErrorPayload::from_generic_error(&GenericError::UnknownCallType(
        String::from("video_generation"),
    ));
    assert_eq!(payload.kind, "ValueError");
    assert_eq!(
        payload.message,
        "no executor is registered for the call type video_generation"
    );
    assert_eq!(payload.status_code, None);
}

#[test]
fn error_generic_class_cause_stays_plain() {
    let error = GenericError::from(plain_error("bad gateway"));
    let payload = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.message, "bad gateway");
}

#[test]
fn error_generic_argument_cause_names_the_argument() {
    let error = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Argument {
            key: String::from("temperature"),
            expected: "a float",
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
    }));
    let payload = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.message, "the temperature argument is not a float");
}

#[test]
fn error_payload_plain_has_every_field_unset() {
    let payload = NativeErrorPayload::plain("ValueError", String::from("nope"));
    assert_eq!(payload.kind, "ValueError");
    assert_eq!(payload.message, "nope");
    assert_eq!(payload.status_code, None);
    assert_eq!(payload.llm_provider, None);
    assert_eq!(payload.model, None);
    assert_eq!(payload.body, None);
    assert!(payload.headers.is_empty());
    assert_eq!(payload.num_retries, None);
    assert_eq!(payload.max_retries, None);
}

#[test]
fn error_item_marks_the_payload_as_an_error() {
    let payload = NativeErrorPayload::plain("ValueError", String::from("nope"));
    let item = payload.error_item().unwrap();
    assert!(
        matches!(item, Json::Object(_)),
        "the error item is not an object"
    );
    if let Json::Object(fields) = item {
        assert_eq!(fields.get("error"), Some(&Json::Bool(true)));
        assert_eq!(
            fields.get("type"),
            Some(&Json::Text(String::from("ValueError")))
        );
        assert_eq!(
            fields.get("message"),
            Some(&Json::Text(String::from("nope")))
        );
    }
}

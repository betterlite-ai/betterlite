#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::{proxy::ProxyPolicy, types::ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::{reply::reply, server::serve};
use betterlite_models::controls::call_params::DropParams;
use betterlite_models::decisions::Json;
use betterlite_models::params::ParameterError;
use betterlite_openai::compatible_embedding::{EmbeddingCall, Mode};
use betterlite_openai::embedding::{EmbeddingRequest, EncodingFormat};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::EmbeddingRow;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use url::Url;

use super::{Supported, checked_request};
use crate::anthropic_dispatch::gateway::logging::{self, TracingSink};
use crate::compatible_embedding_call::{SharedEmbedding, send_shared, shared_plan};
use crate::compatible_providers::Compatible;
use crate::compatible_providers::tests::live_credentials::{
    catalog, config, embedding, entry as live_entry,
};
use crate::openai_dispatch::headers::{Transport, checked_input, is_row_option, merged_request};
use crate::operation::{EmbeddingOperation, OperationError};
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{live_runtime, manager};
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::gateway::params::embedding::embedding_options;

const OLDER: &str = "text-embedding-ada-002";
const NEWER: &str = "text-embedding-3-small";

fn deployment(model: &str) -> Deployment {
    Deployment {
        model: model.to_owned(),
        api_base: String::from("http://127.0.0.1:9/v1"),
        endpoint: Url::parse("http://127.0.0.1:9/v1/chat/completions").unwrap(),
        api_key: None,
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        legacy: None,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: None,
        aws_environment: None,
    }
}

fn request(body: &str) -> EmbeddingRequest {
    serde_json::from_str(body).unwrap()
}

#[test]
fn an_older_openai_model_refuses_dimensions_before_sending() {
    let given = request(r#"{"input":"a","dimensions":8}"#);
    let refused = checked_request(&given, "openai", &deployment(OLDER)).unwrap_err();
    let OperationError::Parameters {
        source: ParameterError::Unsupported { model, names },
    } = refused
    else {
        panic!("dimensions is refused as an unsupported parameter");
    };
    assert_eq!(model, OLDER);
    assert_eq!(names, [String::from("dimensions")]);
}

#[rstest]
#[case::call_flag(r#"{"input":"a","dimensions":8,"drop_params":true}"#, false, None)]
#[case::global_flag(r#"{"input":"a","dimensions":8}"#, true, None)]
#[case::deployment_flag(r#"{"input":"a","dimensions":8}"#, false, Some(true))]
fn a_drop_flag_drops_dimensions_on_an_older_model(
    #[case] body: &str,
    #[case] global: bool,
    #[case] deployed: Option<bool>,
) {
    let mut entry = deployment(OLDER);
    entry.global_drop_params = global;
    entry.drop_params = deployed.map(DropParams::Flag);
    let sent = checked_request(&request(body), "openai", &entry).unwrap();
    assert_eq!(sent.dimensions, None);
    assert!(!sent.passthrough.contains_key("drop_params"));
}

#[test]
fn a_false_call_flag_still_refuses_dimensions() {
    let given = request(r#"{"input":"a","dimensions":8,"drop_params":false}"#);
    checked_request(&given, "openai", &deployment(OLDER)).unwrap_err();
}

#[test]
fn allowed_openai_params_keeps_dimensions_on_an_older_model() {
    let given = request(r#"{"input":"a","dimensions":8,"allowed_openai_params":["dimensions"]}"#);
    let sent = checked_request(&given, "openai", &deployment(OLDER)).unwrap();
    assert_eq!(sent.dimensions, Some(8));
    assert!(!sent.passthrough.contains_key("allowed_openai_params"));
}

#[rstest]
#[case::newer_openai_model("openai", NEWER)]
#[case::azure_any_model("azure", OLDER)]
fn dimensions_stay_where_the_provider_supports_them(#[case] provider: &str, #[case] model: &str) {
    let given = request(r#"{"input":"a","dimensions":8}"#);
    let sent = checked_request(&given, provider, &deployment(model)).unwrap();
    assert_eq!(sent.dimensions, Some(8));
}

#[test]
fn additional_drop_params_removes_user_and_keeps_dimensions() {
    let given =
        request(r#"{"input":"a","dimensions":8,"user":"u1","additional_drop_params":["user"]}"#);
    let sent = checked_request(&given, "openai", &deployment(NEWER)).unwrap();
    assert_eq!(sent.user, None);
    assert_eq!(sent.dimensions, Some(8));
    assert!(!sent.passthrough.contains_key("additional_drop_params"));
}

#[test]
fn the_deployment_additional_drop_params_apply_without_a_call_list() {
    let mut entry = deployment(NEWER);
    entry.additional_drop_params = vec![String::from("user")];
    let given = request(r#"{"input":"a","user":"u1"}"#);
    let sent = checked_request(&given, "openai", &entry).unwrap();
    assert_eq!(sent.user, None);
}

#[rstest]
#[case::openai_reads_the_named_format("openai", Some(EncodingFormat::Base64))]
#[case::nvidia_reads_the_named_format("nvidia_nim", Some(EncodingFormat::Base64))]
#[case::azure_drops_it("azure", None)]
#[case::cohere_chat_drops_it("cohere_chat", None)]
fn a_dropped_encoding_format_survives_only_on_openai(
    #[case] provider: &str,
    #[case] expected: Option<EncodingFormat>,
) {
    let given = request(
        r#"{"input":"a","encoding_format":"base64","additional_drop_params":["encoding_format"]}"#,
    );
    let sent = checked_request(&given, provider, &deployment(NEWER)).unwrap();
    assert_eq!(sent.encoding_format, expected);
}

#[test]
fn provider_kwargs_and_the_header_maps_stay_while_null_and_litellm_kwargs_leave() {
    let given = request(
        r#"{"input":"a","custom":1,"empty":null,"headers":{"x-a":"1"},"extra_headers":{"x-b":"2"},"mock_response":[0.5]}"#,
    );
    let sent = checked_request(&given, "openai", &deployment(NEWER)).unwrap();
    assert_eq!(
        sent.passthrough.get("extra_body"),
        Some(&serde_json::from_str(r#"{"custom":1}"#).unwrap())
    );
    assert!(sent.passthrough.contains_key("headers"));
    assert!(sent.passthrough.contains_key("extra_headers"));
    assert!(!sent.passthrough.contains_key("mock_response"));
    assert!(!sent.passthrough.contains_key("empty"));
    assert!(!sent.passthrough.contains_key("custom"));
    assert_eq!(sent.input, given.input);
}

// main.py hands neither its default_params nor a cache ttl to the provider; only Azure reads api_version itself
#[rstest]
#[case::openai("openai", false)]
#[case::azure("azure", true)]
fn gateway_options_stay_out_of_the_openai_body(#[case] provider: &str, #[case] kept: bool) {
    let given = request(r#"{"input":"a","api_version":"2024-02-01","api_type":"custom","ttl":60}"#);
    let sent = checked_request(&given, provider, &deployment(NEWER)).unwrap();
    assert_eq!(sent.passthrough.contains_key("api_version"), kept);
    assert!(!sent.passthrough.contains_key("ttl"));
    assert!(!sent.passthrough.contains_key("extra_body"));
}

// utils.py skips another provider's routing kwargs and takes model out of extra_body; the rest stays whole for the transport
#[rstest]
#[case::openai("openai")]
#[case::azure("azure")]
fn extra_body_stays_whole_without_its_model_or_foreign_provider_kwargs(#[case] provider: &str) {
    let given = request(
        r#"{"input":"a","dimensions":8,"vertex_project":"p","aws_region_name":"r","custom":true,"extra_body":{"model":"other","api_base":"https://elsewhere.test","nested":{"deep":1}}}"#,
    );
    let sent = checked_request(&given, provider, &deployment(NEWER)).unwrap();
    let expected = serde_json::from_str(
        r#"{"api_base":"https://elsewhere.test","nested":{"deep":1},"custom":true}"#,
    )
    .unwrap();
    assert_eq!(sent.passthrough.get("extra_body"), Some(&expected));
    assert_eq!(sent.passthrough.len(), 1);
    assert_eq!(sent.dimensions, Some(8));
    assert_eq!(sent.model, None);
}

fn row() -> EmbeddingRow {
    EmbeddingRow {
        passthrough: IndexMap::new(),
        default_headers: None,
        allowed_openai_params: None,
        dimensions: Some(8),
        encoding_format: Some(String::from("base64")),
        user: Some(String::from("row-user")),
        extra_body: Some(serde_json::from_str::<Json>(r#"{"custom":1}"#).unwrap()),
        headers: Some(Headers::from([(String::from("x-row"), String::from("1"))])),
        extra_headers: Some(Headers::from([(
            String::from("x-extra"),
            String::from("1"),
        )])),
        api_version: Some(String::from("2024-02-01")),
        max_retries: Some(4),
        azure_ad_token: Some(SecretString::from("row-token")),
    }
}

#[test]
fn azure_receives_the_effective_retry_count_as_a_client_option() {
    let given = request(r#"{"input":"a","max_retries":0,"timeout":5}"#);
    let (merged, _) = merged_request(&given, row()).unwrap();
    let sent = checked_request(&merged, "azure", &deployment(NEWER)).unwrap();
    assert_eq!(sent.passthrough.get("max_retries").unwrap(), 0_u32);
    assert_eq!(sent.passthrough.get("timeout").unwrap(), 5_u32);
    let (defaults, _) = merged_request(&request(r#"{"input":"a"}"#), row()).unwrap();
    let deployed = checked_request(&defaults, "azure", &deployment(NEWER)).unwrap();
    assert_eq!(deployed.passthrough.get("max_retries").unwrap(), 4_u32);
}

#[test]
fn the_row_fills_what_the_call_left_out() {
    let (merged, transport) =
        merged_request(&request(r#"{"input":"a","headers":null}"#), row()).unwrap();
    assert_eq!(merged.dimensions, Some(8));
    assert_eq!(merged.encoding_format, Some(EncodingFormat::Base64));
    assert_eq!(merged.user.as_deref(), Some("row-user"));
    assert_eq!(
        merged.passthrough.get("extra_body"),
        Some(&serde_json::from_str(r#"{"custom":1}"#).unwrap())
    );
    assert!(!merged.passthrough.contains_key("headers"));
    assert!(!merged.passthrough.contains_key("extra_headers"));
    assert_eq!(
        transport.headers,
        Headers::from([
            (String::from("x-row"), String::from("1")),
            (String::from("x-extra"), String::from("1"))
        ])
    );
    assert_eq!(
        merged
            .passthrough
            .get("api_version")
            .and_then(|value| value.as_str()),
        Some("2024-02-01")
    );
    assert_eq!(
        transport.token.as_ref().map(ExposeSecret::expose_secret),
        Some("row-token")
    );
}

// the header maps leave the request with the token, so neither the merged nor the checked request prints a credential
#[test]
fn no_request_debug_text_carries_a_deployment_or_caller_credential() {
    let mut options = row();
    options.extra_headers = Some(Headers::from([(
        String::from("x-api-key"),
        String::from("row-secret"),
    )]));
    let body = r#"{"input":"a","headers":{"authorization":"Bearer caller-secret"},"default_headers":{"authorization":"Bearer default-secret"}}"#;
    let (merged, transport) = merged_request(&request(body), options).unwrap();
    let checked = checked_request(&merged, "openai", &deployment(NEWER)).unwrap();
    let printed = format!("{merged:?} {checked:?}");
    assert!(!printed.contains("default-secret"), "{printed}");
    assert!(!merged.passthrough.contains_key("default_headers"));
    assert!(!printed.contains("row-secret"), "{printed}");
    assert!(!printed.contains("caller-secret"), "{printed}");
    assert!(!printed.contains("row-token"), "{printed}");
    assert_eq!(
        transport.headers,
        Headers::from([
            (
                String::from("authorization"),
                String::from("Bearer caller-secret")
            ),
            (String::from("x-api-key"), String::from("row-secret"))
        ])
    );
}

// each map alone fits the caps; the row's extra entry pushes the merged map one entry or six bytes over
#[rstest]
#[case::count(1024, 1)]
#[case::bytes(1, 0xEFFD)]
fn header_maps_over_the_chat_caps_together_are_refused(#[case] count: usize, #[case] width: usize) {
    let value = "v".repeat(width);
    let entries: Vec<String> = (0..count)
        .map(|index| format!(r#""x-{index}":"{value}""#))
        .collect();
    let body = format!(r#"{{"input":"a","headers":{{{}}}}}"#, entries.join(","));
    let options = serde_json::from_str(r#"{"extra_headers":{"x-row":"1"}}"#).unwrap();
    let Err(OperationError::Parameters {
        source: ParameterError::Encode { .. },
    }) = merged_request(&request(&body), options)
    else {
        panic!("header maps over the caps are refused");
    };
}

#[test]
fn header_maps_inside_the_caps_are_kept() {
    let entries: Vec<String> = (0..1023_usize)
        .map(|index| format!(r#""x-{index}":"v""#))
        .collect();
    let body = format!(r#"{{"input":"a","headers":{{{}}}}}"#, entries.join(","));
    let options = serde_json::from_str(r#"{"extra_headers":{"x-row":"1"}}"#).unwrap();
    let (_merged, transport) = merged_request(&request(&body), options).unwrap();
    assert_eq!(transport.headers.len(), 1024);
}

#[test]
fn the_calls_own_values_win_and_its_token_leaves_the_request() {
    let body = r#"{"input":"a","dimensions":4,"user":"call-user","extra_body":{"other":2},"encoding_format":"float","extra_headers":{"x-call":"2"},"api_version":"2025-01-01","azure_ad_token":"call-token"}"#;
    let (merged, transport) = merged_request(&request(body), row()).unwrap();
    assert_eq!(merged.dimensions, Some(4));
    assert_eq!(merged.user.as_deref(), Some("call-user"));
    assert_eq!(
        merged.passthrough.get("extra_body"),
        Some(&serde_json::from_str(r#"{"other":2}"#).unwrap())
    );
    assert_eq!(merged.encoding_format, Some(EncodingFormat::Float));
    assert_eq!(
        transport.headers,
        Headers::from([
            (String::from("x-call"), String::from("2")),
            (String::from("x-row"), String::from("1"))
        ])
    );
    assert_eq!(
        merged
            .passthrough
            .get("api_version")
            .and_then(|value| value.as_str()),
        Some("2025-01-01")
    );
    assert!(!merged.passthrough.contains_key("azure_ad_token"));
    assert!(!format!("{merged:?}").contains("call-token"));
    assert_eq!(
        transport.token.as_ref().map(ExposeSecret::expose_secret),
        Some("call-token")
    );
}

#[rstest]
#[case::inherit(r#"{"input":"hi","headers":{"x-api-key":"caller-key"}}"#, "END")]
#[case::null_inherits(
    r#"{"input":"hi","headers":{"x-api-key":"caller-key"},"truncate":null}"#,
    "END"
)]
#[case::override_truncate(
    r#"{"input":"hi","headers":{"x-api-key":"caller-key"},"truncate":"START"}"#,
    "START"
)]
fn cohere_validation_keeps_native_options_separate_from_credentials(
    #[case] body: &str,
    #[case] truncate: &str,
) {
    let options = serde_json::from_str(
        r#"{"input_type":"search_document","truncate":"END","extra_headers":{"x-auth-token":"row-token"}}"#,
    )
    .unwrap();
    let (merged, transport) = merged_request(&request(body), options).unwrap();
    let checked = checked_request(&merged, "cohere", &deployment("embed-v4.0")).unwrap();
    let expected = request(&format!(
        r#"{{"input":"hi","input_type":"search_document","truncate":"{truncate}"}}"#
    ));
    assert_eq!(checked.passthrough, expected.passthrough);
    assert_eq!(&transport.headers["x-api-key"], "caller-key");
    assert_eq!(&transport.headers["x-auth-token"], "row-token");
    let debug = format!("{merged:?} {checked:?}");
    assert!(!debug.contains("caller-key"));
    assert!(!debug.contains("row-token"));
}

// A format outside the typed choices must survive until the selected provider handles it.
#[rstest]
#[case::none_on_openai("none", "openai")]
#[case::other_on_openai("binary", "openai")]
#[case::none_on_azure("none", "azure")]
#[case::other_on_azure("binary", "azure")]
#[case::perplexity("base64_int8", "perplexity")]
#[case::cohere("int8", "cohere")]
fn a_row_format_outside_float_and_base64_travels_as_text(
    #[case] format: &str,
    #[case] provider: &str,
) {
    let options = serde_json::from_str(&format!(r#"{{"encoding_format":"{format}"}}"#)).unwrap();
    let (merged, transport) = merged_request(&request(r#"{"input":"a"}"#), options).unwrap();
    assert_eq!(merged.encoding_format, None);
    assert_eq!(
        merged
            .passthrough
            .get("encoding_format")
            .and_then(|value| value.as_str()),
        Some(format)
    );
    assert!(transport.token.is_none());
    let sent = checked_request(&merged, provider, &deployment(NEWER)).unwrap();
    assert_eq!(
        sent.passthrough
            .get("encoding_format")
            .and_then(|value| value.as_str()),
        Some(format)
    );
}

#[rstest]
#[case::the_call_names_a_format(r#"{"input":"a","encoding_format":"float"}"#, "none")]
#[case::the_row_names_a_typed_one(r#"{"input":"a"}"#, "base64")]
fn no_format_text_is_carried_beside_a_typed_format(#[case] body: &str, #[case] format: &str) {
    let options = serde_json::from_str(&format!(r#"{{"encoding_format":"{format}"}}"#)).unwrap();
    let (merged, _) = merged_request(&request(body), options).unwrap();
    assert!(merged.encoding_format.is_some());
    assert!(!merged.passthrough.contains_key("encoding_format"));
}

// the config reads dimensions as a signed 64-bit integer, so a value the request cannot hold fails the call by name
#[rstest]
#[case::negative(-1)]
#[case::past_u32(0x0001_0000_0000)]
fn row_dimensions_outside_u32_fail_by_name(#[case] value: i64) {
    let options = serde_json::from_str(&format!(r#"{{"dimensions":{value}}}"#)).unwrap();
    let Err(OperationError::Parameters {
        source: ParameterError::Encode { source },
    }) = merged_request(&request(r#"{"input":"a"}"#), options)
    else {
        panic!("an out of range row dimensions is refused");
    };
    assert!(source.to_string().contains("dimensions"), "{source}");
}

// router.py spreads the call over the row first, so a row value the call replaced is never read
#[test]
fn a_calls_dimensions_replace_an_out_of_range_row_value() {
    let options = serde_json::from_str(r#"{"dimensions":-1}"#).unwrap();
    let (merged, _) = merged_request(&request(r#"{"input":"a","dimensions":8}"#), options).unwrap();
    assert_eq!(merged.dimensions, Some(8));
}

#[test]
fn row_dimensions_at_the_u32_bounds_are_kept() {
    let options =
        serde_json::from_str(&format!(r#"{{"dimensions":{}}}"#, i64::from(u32::MAX))).unwrap();
    let (merged, _) = merged_request(&request(r#"{"input":"a"}"#), options).unwrap();
    assert_eq!(merged.dimensions, Some(u32::MAX));
}

// main.py hands the merged map as extra_headers to some branches, keeps it for the HTTP headers in others and drops it elsewhere
#[rstest]
#[case::gemini("gemini", true, true)]
#[case::vertex("vertex_ai", true, true)]
#[case::vllm("hosted_vllm", false, true)]
#[case::oci("oci", true, true)]
#[case::bedrock("bedrock", true, true)]
#[case::openai_like("openai_like", true, true)]
#[case::lm_studio("lm_studio", true, true)]
#[case::openai("openai", false, true)]
#[case::mistral("mistral", false, false)]
#[case::fireworks("fireworks_ai", false, false)]
fn the_merged_map_reaches_only_the_branches_main_py_gives_it(
    #[case] slug: &str,
    #[case] as_extra_headers: bool,
    #[case] kept: bool,
) {
    let body = r#"{"input":"a","headers":{"x-shared":"base","x-base":"1"},"extra_headers":{"x-shared":"extra","x-call":"1"}}"#;
    let row: EmbeddingRow =
        serde_json::from_str(r#"{"default_headers":{"x-default":"1"}}"#).unwrap();
    let (mut merged, mut transport) = merged_request(&request(body), row).unwrap();
    assert!(!merged.passthrough.contains_key("extra_headers"));
    transport.route(slug, &mut merged).unwrap();
    let sent = merged.passthrough.get("extra_headers");
    // default_headers configure the OpenAI and Azure SDK clients only, so no extra_headers branch receives them
    let expected = Headers::from([
        (String::from("x-shared"), String::from("extra")),
        (String::from("x-base"), String::from("1")),
        (String::from("x-call"), String::from("1")),
    ]);
    let encoded = serde_json::to_value(expected).unwrap();
    assert_eq!(
        sent.map(|map| serde_json::to_value(map).unwrap()),
        as_extra_headers.then_some(encoded)
    );
    assert_eq!(transport.headers.is_empty(), !kept);
    assert_eq!(
        transport.headers.contains_key("x-default"),
        kept && slug != "hosted_vllm"
    );
}

#[test]
fn a_token_that_is_not_text_is_refused() {
    let given = request(r#"{"input":"a","azure_ad_token":1}"#);
    let Err(_refused) = merged_request(&given, EmbeddingRow::default()) else {
        panic!("a token that is not text is refused");
    };
}

#[test]
fn the_row_allowlist_yields_to_an_explicit_empty_call_list() {
    let mut options = row();
    options.allowed_openai_params = Some(vec![String::from("dimensions")]);
    let (merged, _) = merged_request(&request(r#"{"input":"a"}"#), options.clone()).unwrap();
    let sent = checked_request(&merged, "openai", &deployment(OLDER)).unwrap();
    assert_eq!(sent.dimensions, Some(8));
    assert!(!sent.passthrough.contains_key("allowed_openai_params"));
    let empty = request(r#"{"input":"a","allowed_openai_params":[]}"#);
    let (overridden, _) = merged_request(&empty, options).unwrap();
    checked_request(&overridden, "openai", &deployment(OLDER)).unwrap_err();
}

#[rstest]
#[case::vertex("vertex_ai")]
#[case::cohere("cohere")]
#[case::cohere_chat("cohere_chat")]
#[case::jina("jina_ai")]
#[case::voyage("voyage")]
#[case::infinity("infinity")]
#[case::perplexity("perplexity")]
fn provider_specific_support_rejects_user_or_drops_only_user(#[case] provider: &str) {
    assert!(Supported::for_provider(provider, NEWER).is_some());
    let given = request(r#"{"input":"a","dimensions":8,"user":"u"}"#);
    let mut entry = deployment(NEWER);
    let Err(OperationError::Parameters {
        source: ParameterError::Unsupported { names, .. },
    }) = checked_request(&given, provider, &entry)
    else {
        panic!("user must be refused");
    };
    assert_eq!(names, ["user"]);
    entry.global_drop_params = true;
    let sent = checked_request(&given, provider, &entry).unwrap();
    assert_eq!(sent.user, None);
    assert_eq!(sent.dimensions, Some(8));
}

#[test]
fn vertex_float_is_a_no_op_and_credentials_still_reach_the_installed_guard() {
    let given = request(
        r#"{"input":"a","encoding_format":"float","vertex_credentials":null,"vertex_ai_credentials":"two","additional_drop_params":["vertex_credentials"]}"#,
    );
    let sent = checked_request(&given, "vertex_ai", &deployment(NEWER)).unwrap();
    assert_eq!(sent.encoding_format, None);
    assert!(sent.passthrough.contains_key("vertex_credentials"));
    assert!(sent.passthrough.contains_key("vertex_ai_credentials"));
}

#[rstest]
#[case::sentinel(" NoNe ")]
#[case::custom("custom-value")]
fn explicit_format_text_precedes_even_a_typed_row_default(#[case] text: &str) {
    let mut given = request(r#"{"input":"a"}"#);
    given.passthrough.insert(
        String::from("encoding_format"),
        serde_json::to_value(text).unwrap(),
    );
    let (merged, _transport) = merged_request(&given, row()).unwrap();
    let sent = checked_request(&merged, "openai", &deployment(NEWER)).unwrap();
    assert_eq!(sent.encoding_format, None);
    assert_eq!(
        sent.passthrough
            .get("encoding_format")
            .and_then(|value| value.as_str()),
        Some(text)
    );
}

#[rstest]
#[case::mistral("mistral", "mistral-embed", None, Some(EncodingFormat::Base64))]
#[case::cohere_chat("cohere_chat", "embed-v4.0", Some(8), Some(EncodingFormat::Base64))]
#[case::voyage_context("voyage", "voyage-context-3", Some(8), Some(EncodingFormat::Base64))]
#[case::voyage_multimodal("voyage", "voyage-multimodal-3", Some(8), None)]
#[case::nomic("fireworks_ai", "nomic-ai/embed", Some(8), None)]
#[case::other_fireworks("fireworks_ai", "other", None, None)]
#[case::ovh("ovhcloud", "embed", None, None)]
#[case::samba("sambanova", "embed", None, None)]
#[case::gigachat("gigachat", "embed", None, None)]
#[case::volcengine("volcengine", "embed", None, Some(EncodingFormat::Base64))]
fn the_model_support_list_filters_each_optional_parameter(
    #[case] provider: &str,
    #[case] model: &str,
    #[case] dimensions: Option<u32>,
    #[case] format: Option<EncodingFormat>,
) {
    assert!(Supported::for_provider(provider, model).is_some());
    let given =
        request(r#"{"input":"a","dimensions":8,"encoding_format":"base64","drop_params":true}"#);
    let sent = checked_request(&given, provider, &deployment(model)).unwrap();
    assert_eq!(sent.dimensions, dimensions);
    assert_eq!(sent.encoding_format, format);
}

#[rstest]
#[case::nebius("nebius")]
#[case::wandb("wandb")]
#[case::cometapi("cometapi")]
#[case::edenai("edenai")]
#[case::openrouter("openrouter")]
#[case::nvidia("nvidia_nim")]
#[case::dashscope("dashscope")]
#[case::qwencloud("qwencloud")]
#[case::qwen_ai_platform("qwen_ai_platform")]
fn compatible_models_honor_the_call_drop_list(#[case] provider: &str) {
    let given = request(
        r#"{"input":"a","user":"u","dimensions":8,"additional_drop_params":["dimensions"]}"#,
    );
    let sent = checked_request(&given, provider, &deployment(OLDER)).unwrap();
    assert_eq!(sent.user.as_deref(), Some("u"));
    assert_eq!(sent.dimensions, None);
}

#[rstest]
#[case::openai("openai")]
#[case::azure("azure")]
#[case::proxy("litellm_proxy")]
#[case::together("together_ai")]
#[case::nebius("nebius")]
#[case::wandb("wandb")]
#[case::cometapi("cometapi")]
#[case::openai_like("openai_like")]
#[case::copilot("github_copilot")]
fn each_plain_provider_checks_its_options_with_an_empty_list(#[case] provider: &str) {
    let support = Supported::for_provider(provider, NEWER).expect("a checked provider");
    assert!(support.0.is_empty());
}

#[rstest]
#[case::unsupported("int8", false, None)]
#[case::dropped("int8", true, None)]
#[case::supported("base64", true, Some("base64"))]
fn volcengine_validates_the_format_value_before_answering_a_mock(
    #[case] format: &str,
    #[case] drop_params: bool,
    #[case] retained: Option<&str>,
) {
    let body =
        format!(r#"{{"input":"hi","encoding_format":"{format}","drop_params":{drop_params}}}"#);
    let given = EmbeddingRequest::parse(body.as_bytes()).unwrap();
    let checked = checked_request(&given, "volcengine", &deployment("doubao-embedding"));
    if !drop_params {
        assert!(checked.is_err());
        return;
    }
    let sent = checked.unwrap();
    assert!(!sent.passthrough.contains_key("encoding_format"));
    let encoded = sent
        .encoding_format
        .map(|value| serde_json::to_string(&value).unwrap());
    assert_eq!(encoded, retained.map(|text| format!("\"{text}\"")));
}

#[test]
fn a_provider_outside_the_check_has_no_support_list() {
    assert!(Supported::for_provider("bedrock", NEWER).is_none());
    assert!(Supported::for_provider("ollama", NEWER).is_none());
    assert!(Supported::for_provider("custom_endpoint", NEWER).is_none());
}

#[rstest]
#[case::unmapped("bedrock", NEWER, None, None)]
#[case::text_v1("bedrock", "amazon.titan-embed-text-v1", None, None)]
#[case::image("bedrock", "amazon.titan-embed-image-v1", Some(8), None)]
#[case::text_v2("bedrock", "amazon.titan-embed-text-v2:0", Some(8), Some("int8"))]
#[case::cohere("bedrock", "cohere.embed-v4", Some(8), Some("int8"))]
#[case::marengo("bedrock", "twelvelabs.marengo-embed-2-7", None, Some("int8"))]
#[case::nova("bedrock", "amazon.nova-2-multimodal-embeddings-v1:0", Some(8), None)]
#[case::sap("sap", OLDER, None, Some("int8"))]
#[case::sap_new("sap", NEWER, Some(8), Some("int8"))]
#[case::oci("oci", NEWER, Some(8), None)]
#[case::sagemaker("sagemaker", "voyage-3", Some(8), Some("int8"))]
#[case::sagemaker_hf("sagemaker", "hf", None, None)]
#[case::ollama("ollama", NEWER, Some(8), None)]
#[case::hosted_vllm("hosted_vllm", NEWER, Some(8), Some("int8"))]
#[case::watsonx("watsonx", NEWER, None, None)]
#[case::triton("triton", NEWER, None, None)]
#[case::custom("custom_endpoint", NEWER, None, None)]
fn mocks_use_the_models_support_list_without_changing_live_adapter_selection(
    #[case] provider: &str,
    #[case] model: &str,
    #[case] dimensions: Option<u32>,
    #[case] format: Option<&str>,
) {
    assert!(!Supported::should_check(provider, model, false));
    assert!(Supported::should_check(provider, model, true));
    let given = EmbeddingRequest::parse(
        br#"{"input":"hi","dimensions":8,"encoding_format":"int8","drop_params":true}"#,
    )
    .unwrap();
    let sent = checked_request(&given, provider, &deployment(model)).unwrap();
    assert_eq!(sent.dimensions, dimensions);
    assert_eq!(
        sent.passthrough
            .get("encoding_format")
            .and_then(|value| value.as_str()),
        format
    );
}

#[rstest]
#[case::native_option("chunk_size", true)]
#[case::input_type("input_type", true)]
#[case::model("model", false)]
#[case::owned_connection("api_key", false)]
#[case::named_argument("dimensions", false)]
#[case::secret_name("client_secret", false)]
#[case::price("input_cost_per_token", false)]
#[case::aws_scope("aws_region_name", false)]
#[case::vertex_scope("vertex_project", false)]
fn a_row_spreads_only_its_provider_options(#[case] name: &str, #[case] spread: bool) {
    assert_eq!(is_row_option(name), spread);
}

// LM Studio supports no OpenAI name, so a row's free-text format is refused before dispatch or dropped under drop_params
#[rstest]
#[case::strict(r#"{"input":"hi"}"#, false)]
#[case::dropping(r#"{"input":"hi","drop_params":true}"#, true)]
fn lm_studio_checks_a_rows_free_text_format_before_the_adapter(
    #[case] body: &str,
    #[case] dropping: bool,
) {
    assert!(!Supported::should_check("lm_studio", NEWER, false));
    let row: EmbeddingRow = serde_json::from_str(r#"{"encoding_format":"int8"}"#).unwrap();
    let (merged, _) = merged_request(&request(body), row).unwrap();
    assert!(merged.passthrough.contains_key("encoding_format"));
    match checked_input(merged, "lm_studio", &deployment(NEWER), false) {
        Ok(sent) => {
            assert!(dropping);
            assert!(!sent.passthrough.contains_key("encoding_format"));
        }
        Err(OperationError::Parameters {
            source: ParameterError::Unsupported { names, .. },
        }) => {
            assert!(!dropping);
            assert!(
                names.contains(&String::from("encoding_format")),
                "{names:?}"
            );
        }
        Err(other) => panic!("a format refusal was expected: {other}"),
    }
}

#[test]
fn the_operation_debug_names_the_model_and_the_passthrough_keys_alone() {
    let operation = EmbeddingOperation {
        model: String::from("embed-up"),
        request: request(r#"{"input":"a","headers":{"x-api-key":"caller-secret"}}"#),
    };
    let printed = format!("{operation:?}");
    assert!(printed.contains("embed-up"), "{printed}");
    assert!(printed.contains("headers"), "{printed}");
    assert!(!printed.contains("caller-secret"), "{printed}");
}

#[tokio::test]
async fn lm_studio_filters_credentials_before_the_post_and_both_logging_callbacks() {
    let reply_body = r#"{"object":"list","data":[],"model":"embed","usage":{"prompt_tokens":1,"total_tokens":1}}"#;
    let upstream = serve(reply("200 OK", &[], reply_body), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let call = shared_call(&base);
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let records = Mutex::new(Vec::new());
    let record = |details: &Json| {
        records.lock().unwrap().push(format!("{details:?}"));
        Ok(())
    };
    let now = Utc::now().fixed_offset();
    let (mut preview, preview_env) =
        logging::state(&TracingSink, &redactor, "embed", "preview", now).unwrap();
    let ready = shared_plan(shared_call(&base), &mut preview, &preview_env).unwrap();
    let printed = format!("{ready:?}");
    assert!(printed.contains("EmbeddingPlan"));
    assert!(printed.contains("native"));
    assert_no_credentials(&printed);
    assert!(!printed.contains("hidden-value"));
    let (mut state, mut env) =
        logging::state(&TracingSink, &redactor, "embed", "call", now).unwrap();
    env.logger_fn = Some(&record);
    send_shared(call, &client, &mut state, &env).await.unwrap();
    let sent = upstream.finish().unwrap();
    assert_no_credentials(&sent.body);
    assert!(sent.body.contains(r#""extra_body":{"native":true}"#));
    assert!(
        sent.body
            .contains(r#""extra_headers":{"x-api-key":"hidden-value"}"#)
    );
    assert!(!sent.head.to_lowercase().contains("x-api-key"));
    assert_shared_logs(&records.lock().unwrap());
}

fn assert_no_credentials(text: &str) {
    assert!(!text.contains("aws_secret_access_key"));
    assert!(!text.contains("vertex_credentials"));
    assert!(!text.contains("private-aws"));
    assert!(!text.contains("private-vertex"));
}

fn assert_shared_logs(logs: &[String]) {
    assert_eq!(logs.len(), 2);
    assert!(logs.iter().all(|record| record.contains("native")));
    let text = logs.join("");
    assert_no_credentials(&text);
    assert!(text.contains("pre_api_call"));
    assert!(text.contains("post_api_call"));
    assert!(!text.contains("extra_headers"));
    assert!(!text.contains("hidden-value"));
}

fn shared_call(base: &str) -> EmbeddingCall {
    let given = request(
        r#"{"input":"abc","native":true,"aws_secret_access_key":"private-aws","vertex_credentials":"private-vertex"}"#,
    );
    let selected = deployment("embed");
    let member = SelfHosted::LmStudio;
    let operation = EmbeddingOperation {
        model: selected.model.clone(),
        request: checked_input(given, member.slug(), &selected, false).unwrap(),
    };
    let options = embedding_options(member, &operation, &selected).unwrap();
    let headers = Headers::from([(String::from("x-api-key"), String::from("hidden-value"))]);
    SharedEmbedding {
        model: &operation.model,
        input: &convert(&operation.request.input).unwrap(),
        api_base: Some(base),
        api_key: Some(&SecretString::from("own-key")),
        optional_params: &convert(options).unwrap(),
        headers: Some(&headers),
        custom_endpoint: false,
        timeout: Duration::from_secs(5),
        mode: Mode::Async,
    }
    .handler_call()
}

#[rstest]
#[case::explicit(Some("https://api.openai.com/v1"), Some("https://other.invalid"))]
#[case::environment(None, Some("https://api.openai.com/v1"))]
#[case::missing(None, None)]
#[tokio::test]
async fn openai_like_distinguishes_a_supplied_openai_base_from_an_absent_one(
    #[case] explicit: Option<&str>,
    #[case] variable: Option<&str>,
) {
    let environment = variable
        .map(|base| (String::from("OPENAI_LIKE_API_BASE"), base.to_owned()))
        .into_iter()
        .collect();
    let runtime = live_runtime(
        &config("model_list: []\n"),
        &manager(&[]),
        Some(Vec::new()),
        environment,
    );
    let mut selected = live_entry("embed", Some("own"), &runtime);
    if let Some(base) = explicit {
        base.clone_into(&mut selected.api_base);
    }
    let provider = Provider::Compatible(Compatible::from_slug("openai_like").unwrap());
    let prepared = Transport::default()
        .prepare(&provider, &embedding("embed"), &mut selected, &catalog())
        .await;
    if let Some(expected) = explicit.or(variable) {
        prepared.unwrap();
        assert_eq!(selected.api_base, expected);
    } else {
        let Err(OperationError::Parameters {
            source: ParameterError::Encode { source },
        }) = prepared
        else {
            panic!("a missing base must fail validation");
        };
        assert!(source.to_string().contains("Missing API Base"));
    }
}

#[rstest]
#[case::keep("{}", Some("int8"))]
#[case::caller_wins(r#"{"encoding_format":"float"}"#, Some("float"))]
fn hosted_vllm_preserves_extra_body_precedence(
    #[case] extra: &str,
    #[case] expected: Option<&str>,
) {
    let body =
        format!(r#"{{"input":"a","encoding_format":"int8","extra_body":{extra},"dimensions":9}}"#);
    let input = EmbeddingRequest::parse(body.as_bytes()).unwrap();
    let given = checked_input(input, "hosted_vllm", &deployment(NEWER), false).unwrap();
    assert_eq!(given.dimensions, Some(9));
    assert_eq!(
        given.passthrough["extra_body"]["encoding_format"].as_str(),
        expected
    );
    assert!(!given.passthrough.contains_key("encoding_format"));
}

#[rstest]
#[case::ollama("ollama")]
#[case::lm_studio("lm_studio")]
#[case::hosted_vllm("hosted_vllm")]
fn a_named_format_drop_keeps_other_self_hosted_options_for_the_adapter(#[case] slug: &str) {
    let input = EmbeddingRequest::parse(
        br#"{"input":"a","encoding_format":"int8","additional_drop_params":["encoding_format"],"user":"u"}"#,
    ).unwrap();
    let given = checked_input(input, slug, &deployment(NEWER), false).unwrap();
    assert!(!given.passthrough.contains_key("encoding_format"));
    assert!(!given.passthrough.contains_key("extra_body"));
    assert_eq!(given.user.as_deref(), Some("u"));
}

#[rstest]
#[case::bad_request("400 Bad Request", 400)]
#[case::redirect_without_location("300 Multiple Choices", 300)]
#[case::overloaded("503 Service Unavailable", 503)]
#[tokio::test]
async fn shared_header_posts_preserve_failure_status_and_body(
    #[case] status: &str,
    #[case] code: u16,
) {
    let upstream = serve(reply(status, &[], "rejected"), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let now = Utc::now().fixed_offset();
    let (mut state, env) = logging::state(&TracingSink, &redactor, "embed", "call", now).unwrap();
    let error = send_shared(shared_call(&base), &client, &mut state, &env)
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), Some(code));
    assert_eq!(error.to_string(), "rejected");
    assert!(upstream.finish().unwrap().body.contains("hidden-value"));
}

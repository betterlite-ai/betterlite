use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::cisco_verdict_contracts::{
    FallbackAction as CiscoFallback, FlaggedAction, InspectionType,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_config::sections::panw_prisma_airs::FallbackAction as PanwFallback;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_records::error::GuardrailRecordError;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::hook_initializers::purview::initialize_purview;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::error::PurviewHookError;
use betterlite_guardrails::panw_prisma_airs::construct::ConstructError as PanwConstructError;
use betterlite_guardrails::panw_prisma_airs::error_detail::{
    ErrorBody, ErrorCode, ErrorDetail, ErrorType, GuardrailHttpError,
};
use betterlite_guardrails::panw_prisma_airs::tool_scan::{ToolCall, ToolFunction};
use betterlite_guardrails::prisma_airs::error::UnifiedError;
use betterlite_guardrails::prisma_airs::inputs::Inputs;
use betterlite_guardrails::prisma_airs::request_data::{RequestData, ResponsesInput};
use betterlite_guardrails::prisma_airs_masking::Response as MaskingResponse;
use betterlite_guardrails::purview_dlp_evaluation::error_handling::PurviewDlpHttpError;
use betterlite_guardrails::straiker::delivery::settings::{
    SettingsError as StraikerSettingsError, StraikerSettings,
};
use betterlite_guardrails::third_party_init_a::cisco::initialize_cisco;
use betterlite_guardrails::third_party_init_b::panw::{
    PanwFolderArgs, SetParam, initialize_panw_prisma_airs,
};
use betterlite_guardrails::third_party_init_b::straiker::initialize_straiker;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::cisco::config::resolve as cisco_resolve;
use super::super::fields::{log_field, object_value, text_value};
use super::super::hooks::{APPLY, MOD, POST, PRE, STREAM, overrides};
use super::super::panw::config::resolve as panw_resolve;
use super::super::panw::{convert, errors, masking};
use super::super::purview::{hook_failure, identity_of, parse_call_type, timeout_duration};
use super::test_ports::{api_inputs, callback_for, key, one_mode};
use crate::guardrail_dispatch::apply_vendors::APPLY_ONLY;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrails::callback_caps::traits::HookOverrides;

fn params(json: &str) -> LitellmParams {
    decode_litellm_params(json.as_bytes()).unwrap()
}

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn panw_args(entries: Vec<(&str, SetParam)>) -> PanwFolderArgs {
    let set_params = entries
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    PanwFolderArgs {
        name: "guard-panw".to_owned(),
        event_hook: one_mode("pre_call"),
        default_on: true,
        set_params,
    }
}

const fn panw_value(name: &str, value: GuardrailValue) -> (&str, SetParam) {
    (name, SetParam::Value(value))
}

fn panw_tool_call(name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        function: Some(ToolFunction {
            name: Some(name.to_owned()),
            arguments: Some(arguments.to_owned()),
        }),
    }
}

fn panw_merge_fixture() -> (GuardrailApiInputs, Inputs) {
    let mut original = api_inputs(Some(vec!["old".to_owned()]), None);
    original.tool_calls = Some(vec![
        serde_json::from_str(
            r#"{"id":"t0","function":{"name":"f","arguments":"{\"q\":\"new\"}"}}"#,
        )
        .unwrap(),
        serde_json::from_str(r#"{"id":"t1","function":{"name":"g","arguments":{"q":"old"}}}"#)
            .unwrap(),
        serde_json::from_str(r#"{"id":"t2","function":{"name":"h","arguments":{"q":"same"}}}"#)
            .unwrap(),
        serde_json::from_str(r#""raw-call""#).unwrap(),
    ]);
    let scanned = Inputs {
        texts: vec!["masked".to_owned()],
        structured_messages: Vec::new(),
        tool_calls: vec![
            panw_tool_call("f", r#"{"q":"new"}"#),
            panw_tool_call("g", r#"{"q":"new"}"#),
            panw_tool_call("h", r#"{"q":"same"}"#),
            ToolCall { function: None },
        ],
        model: None,
    };
    (original, scanned)
}

fn masking_model() -> MaskingResponse {
    serde_json::from_str(
        r#"{"choices":[{"message":{"content":"MASKED","tool_calls":[{"function":{"arguments":"{\"card\":\"XXXX\"}"}}],"function_call":{"arguments":"{\"card\":\"XXXX\"}"}}}]}"#,
    )
    .unwrap()
}

fn masked_message<'target>(
    target: &'target GuardrailValue,
) -> &'target BTreeMap<String, GuardrailValue> {
    let GuardrailValue::Object(fields) = target else {
        panic!("target remains an object");
    };
    let Some(GuardrailValue::Array(choices)) = fields.get("choices") else {
        panic!("choices");
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        panic!("choice");
    };
    let Some(GuardrailValue::Object(message)) = choice.get("message") else {
        panic!("message");
    };
    message
}

#[test]
fn inspect_cisco_config_resolves_configured_settings_and_rules() {
    let args = initialize_cisco(
        &params(
            r#"{"guardrail":"cisco_ai_defense","mode":"pre_call","api_key":"cisco-key","api_base":"http://cisco.test///","inspection_type":"chat","enabled_rules":["pii-rule",{"rule_name":"custom","entity_types":["EMAIL"],"rule_id":"r-1","classification":"restricted"}],"on_flagged_action":"monitor","fallback_on_error":"allow","timeout":12,"integration_profile_id":"p-1","integration_profile_version":"2","integration_tenant_id":"t-1","integration_type":"app"}"#,
        ),
        Some("guard-cisco"),
    )
    .unwrap();
    let configured = cisco_resolve(&args, &BTreeMap::new()).unwrap();

    assert_eq!(configured.guardrail_name, "guard-cisco");
    assert_eq!(configured.api_key.expose_secret(), "cisco-key");
    assert_eq!(configured.api_base, "http://cisco.test");
    assert_eq!(configured.inspection_type, InspectionType::Chat);
    assert_eq!(configured.inspect_path, "/api/v1/inspect/chat");
    assert_eq!(configured.on_flagged_action, FlaggedAction::Monitor);
    assert_eq!(configured.fallback_on_error, CiscoFallback::Allow);
    assert_eq!(configured.timeout, 12.0_f64);
    assert_eq!(configured.enabled_rules.len(), 2);
    assert_eq!(
        configured.enabled_rules[0].rule_name.as_deref(),
        Some("pii-rule")
    );
    assert!(configured.enabled_rules[0].entity_types.is_empty());
    let second = &configured.enabled_rules[1];
    assert_eq!(second.rule_name.as_deref(), Some("custom"));
    assert_eq!(second.entity_types, vec!["EMAIL".to_owned()]);
    assert_eq!(second.rule_id.as_deref(), Some("r-1"));
    assert_eq!(second.classification.as_deref(), Some("restricted"));
    assert_eq!(configured.integration_profile_id.as_deref(), Some("p-1"));
    assert_eq!(configured.integration_profile_version.as_deref(), Some("2"));
    assert_eq!(configured.integration_tenant_id.as_deref(), Some("t-1"));
    assert_eq!(configured.integration_type.as_deref(), Some("app"));
}

#[test]
fn inspect_cisco_config_reads_environment_and_infers_mcp_surface() {
    let args = initialize_cisco(
        &params(r#"{"guardrail":"cisco_ai_defense","mode":"pre_mcp_call","enabled_rules":["pii"],"inspect_path":"v2/check"}"#),
        Some("guard-cisco"),
    )
    .unwrap();
    let env = environment(&[
        ("CISCO_AI_DEFENSE_API_KEY", "env-key"),
        ("CISCO_AI_DEFENSE_API_BASE", "https://env.cisco.test/"),
        ("CISCO_AI_DEFENSE_ON_FLAGGED_ACTION", "monitor"),
        ("CISCO_AI_DEFENSE_FALLBACK_ON_ERROR", "allow"),
        ("CISCO_AI_DEFENSE_TIMEOUT", "120"),
    ]);
    let configured = cisco_resolve(&args, &env).unwrap();

    assert_eq!(configured.api_key.expose_secret(), "env-key");
    assert_eq!(configured.api_base, "https://env.cisco.test");
    assert_eq!(configured.inspection_type, InspectionType::Mcp);
    assert_eq!(configured.inspect_path, "/v2/check");
    assert_eq!(configured.on_flagged_action, FlaggedAction::Monitor);
    assert_eq!(configured.fallback_on_error, CiscoFallback::Allow);
    assert_eq!(configured.timeout, 60.0_f64);

    let inferred = initialize_cisco(
        &params(r#"{"guardrail":"cisco_ai_defense","mode":"pre_mcp_call"}"#),
        Some("guard-inferred"),
    )
    .unwrap();
    let inferred_env = environment(&[("CISCO_AI_DEFENSE_API_KEY", "env-key")]);
    let inferred_configured = cisco_resolve(&inferred, &inferred_env).unwrap();
    assert_eq!(inferred_configured.inspection_type, InspectionType::Mcp);
    assert_eq!(inferred_configured.inspect_path, "/api/v1/inspect/mcp");
    assert_eq!(inferred_configured.on_flagged_action, FlaggedAction::Block);
    assert_eq!(inferred_configured.fallback_on_error, CiscoFallback::Block);
    assert_eq!(inferred_configured.timeout, 10.0_f64);
}

#[test]
fn inspect_cisco_config_rejects_missing_key() {
    let args = initialize_cisco(
        &params(r#"{"guardrail":"cisco_ai_defense","mode":"pre_call"}"#),
        Some("guard-cisco"),
    )
    .unwrap();
    let missing = cisco_resolve(&args, &BTreeMap::new()).unwrap_err();
    assert!(matches!(missing, InspectVendorError::CiscoMissingSecrets));
    assert!(!missing.skips_startup());
}

#[test]
fn inspect_cisco_config_defaults_invalid_values() {
    let args = initialize_cisco(
        &params(
            r#"{"guardrail":"cisco_ai_defense","mode":"pre_call","api_key":"k","fallback_on_error":"block","timeout":0.25}"#,
        ),
        Some("guard-cisco"),
    )
    .unwrap();
    let env = environment(&[
        ("CISCO_AI_DEFENSE_INSPECTION_TYPE", "bogus"),
        ("CISCO_AI_DEFENSE_ON_FLAGGED_ACTION", "bogus"),
        ("CISCO_AI_DEFENSE_FALLBACK_ON_ERROR", "bogus"),
        ("CISCO_AI_DEFENSE_TIMEOUT", "not-a-number"),
    ]);
    let configured = cisco_resolve(&args, &env).unwrap();
    assert_eq!(configured.inspection_type, InspectionType::Chat);
    assert_eq!(configured.on_flagged_action, FlaggedAction::Block);
    assert_eq!(configured.fallback_on_error, CiscoFallback::Block);
    assert_eq!(configured.timeout, 1.0_f64);

    let env_only = initialize_cisco(
        &params(r#"{"guardrail":"cisco_ai_defense","mode":"pre_call","api_key":"k"}"#),
        Some("guard-cisco"),
    )
    .unwrap();
    let env_only_values = environment(&[
        ("CISCO_AI_DEFENSE_FALLBACK_ON_ERROR", "bogus"),
        ("CISCO_AI_DEFENSE_TIMEOUT", "invalid"),
    ]);
    let env_configured = cisco_resolve(&env_only, &env_only_values).unwrap();
    assert_eq!(env_configured.fallback_on_error, CiscoFallback::Block);
    assert_eq!(env_configured.timeout, 10.0_f64);
}

#[test]
fn inspect_panw_config_resolves_parameters_and_flags() {
    let args = initialize_panw_prisma_airs(
        &params(
            r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"panw-key","api_base":"https://panw.test","profile_name":"profile-1","app_name":"my-app","mask_on_block":true,"fallback_on_error":"allow","timeout":15,"violation_message_template":"blocked: {category}","default_on":true,"experimental_use_latest_role_message_only":true}"#,
        ),
        Some("guard-panw"),
    )
    .unwrap();
    let configured = panw_resolve(&args, &BTreeMap::new()).unwrap();
    assert_eq!(configured.guardrail_name, "guard-panw");
    assert_eq!(configured.api_key.expose_secret(), "panw-key");
    assert_eq!(configured.api_base, "https://panw.test");
    assert_eq!(configured.profile_name.as_deref(), Some("profile-1"));
    assert_eq!(configured.app_name, "LiteLLM-my-app");
    assert!(configured.masking.mask_on_block);
    assert!(configured.masking.content.request_content);
    assert!(configured.masking.content.response_content);
    assert_eq!(configured.fallback_on_error, PanwFallback::Allow);
    assert_eq!(configured.timeout, 15.0_f64);
    assert_eq!(
        configured.violation_message_template.as_deref(),
        Some("blocked: {category}")
    );
    assert!(configured.default_on);
    assert_eq!(configured.latest_role_message_only, Some(true));
}

#[test]
fn inspect_panw_config_applies_defaults_when_sparse() {
    let sparse = initialize_panw_prisma_airs(
        &params(
            r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"k","app_name":"","mask_request_content":true,"timeout":3}"#,
        ),
        Some("guard-panw"),
    )
    .unwrap();
    let configured = panw_resolve(&sparse, &BTreeMap::new()).unwrap();
    assert_eq!(configured.app_name, "LiteLLM");
    assert!(!configured.masking.mask_on_block);
    assert!(configured.masking.content.request_content);
    assert!(!configured.masking.content.response_content);
    assert_eq!(configured.fallback_on_error, PanwFallback::Block);
    assert_eq!(configured.timeout, 3.0_f64);
    assert_eq!(configured.latest_role_message_only, None);
    assert!(!configured.default_on);
}

#[test]
fn inspect_panw_mask_on_block_enables_content_masks_despite_false_flags() {
    let args = initialize_panw_prisma_airs(
        &params(
            r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"k","mask_on_block":true,"mask_request_content":false,"mask_response_content":false}"#,
        ),
        Some("guard-panw"),
    )
    .unwrap();
    let configured = panw_resolve(&args, &BTreeMap::new()).unwrap();

    assert!(configured.masking.mask_on_block);
    assert!(configured.masking.content.request_content);
    assert!(configured.masking.content.response_content);
}

#[test]
fn inspect_panw_config_reads_environment_and_defaults() {
    let args = initialize_panw_prisma_airs(
        &params(r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","mask_on_block":null}"#),
        Some("guard-panw"),
    )
    .unwrap();
    let env = environment(&[
        ("PANW_PRISMA_AIRS_API_KEY", "env-panw"),
        ("PANW_PRISMA_AIRS_API_BASE", "https://env.panw.test"),
    ]);
    let configured = panw_resolve(&args, &env).unwrap();

    assert_eq!(configured.api_key.expose_secret(), "env-panw");
    assert_eq!(configured.api_base, "https://env.panw.test");
    assert_eq!(configured.app_name, "LiteLLM");
    assert!(!configured.masking.mask_on_block);
    assert!(!configured.masking.content.request_content);
    assert!(!configured.masking.content.response_content);
    assert_eq!(configured.fallback_on_error, PanwFallback::Block);
    assert_eq!(configured.timeout, 10.0_f64);
    assert_eq!(configured.profile_name, None);
    assert_eq!(configured.violation_message_template, None);
    assert_eq!(configured.latest_role_message_only, None);
    assert!(!configured.default_on);
}

#[test]
fn inspect_panw_config_rejects_missing_key_and_invalid_params() {
    let missing_args = initialize_panw_prisma_airs(
        &params(r#"{"guardrail":"panw_prisma_airs","mode":"pre_call"}"#),
        Some("guard-panw"),
    )
    .unwrap();
    let missing_error = panw_resolve(&missing_args, &BTreeMap::new()).unwrap_err();
    assert!(matches!(
        missing_error,
        InspectVendorError::Panw(PanwConstructError::MissingApiKey)
    ));
    assert!(missing_error.skips_startup());

    let bad_bool = panw_args(vec![
        ("api_key", SetParam::Secret(SecretString::from("k"))),
        panw_value("mask_on_block", GuardrailValue::Text("yes".to_owned())),
    ]);
    let bool_error = panw_resolve(&bad_bool, &BTreeMap::new()).unwrap_err();
    assert!(matches!(
        &bool_error,
        InspectVendorError::InvalidParam("mask_on_block", detail)
            if detail == "expected a boolean, got a string"
    ));
    assert!(bool_error.skips_startup());

    let bad_text = panw_args(vec![
        ("api_key", SetParam::Secret(SecretString::from("k"))),
        panw_value("app_name", GuardrailValue::SignedInteger(5)),
    ]);
    let text_error = panw_resolve(&bad_text, &BTreeMap::new()).unwrap_err();
    assert!(matches!(
        &text_error,
        InspectVendorError::InvalidParam("app_name", detail)
            if detail == "expected a string, got a number"
    ));
}

#[test]
fn inspect_panw_config_validates_timeout_text_and_type() {
    let bad_timeout_text = panw_args(vec![
        ("api_key", SetParam::Secret(SecretString::from("k"))),
        panw_value("timeout", GuardrailValue::Text(" inf ".to_owned())),
    ]);
    let timeout_text_error = panw_resolve(&bad_timeout_text, &BTreeMap::new()).unwrap_err();
    assert!(matches!(
        &timeout_text_error,
        InspectVendorError::InvalidParam("timeout", detail)
            if detail == "expected a finite number"
    ));

    let bad_timeout_type = panw_args(vec![
        ("api_key", SetParam::Secret(SecretString::from("k"))),
        panw_value("timeout", GuardrailValue::Boolean(true)),
    ]);
    let timeout_type_error = panw_resolve(&bad_timeout_type, &BTreeMap::new()).unwrap_err();
    assert!(matches!(
        &timeout_type_error,
        InspectVendorError::InvalidParam("timeout", detail)
            if detail == "expected a number, got a boolean"
    ));

    let trimmed = panw_args(vec![
        ("api_key", SetParam::Secret(SecretString::from("k"))),
        panw_value("timeout", GuardrailValue::Text(" 7.5 ".to_owned())),
    ]);
    let configured = panw_resolve(&trimmed, &BTreeMap::new()).unwrap();
    assert_eq!(configured.timeout, 7.5_f64);
}

#[test]
fn inspect_panw_convert_reads_request_data() {
    let data: Object = serde_json::from_str(
        r#"{"litellm_call_id":"call-1","model":"gpt-4o","user":"alice","litellm_trace_id":"trace-1","metadata":{"k":"v"},"mcp_tool_name":"search","name":"args-name","arguments":{"q":"x"},"mcp_arguments":"raw","mcp_server_name":"srv","server_name":"sname","server_id":"sid","proxy_server_request":{"url":"http://proxy/v1/messages"},"instructions":"be nice","input":"hello"}"#,
    )
    .unwrap();
    let request = convert::request_data(&data);
    assert_eq!(request.litellm_call_id.as_deref(), Some("call-1"));
    assert_eq!(request.model.as_deref(), Some("gpt-4o"));
    assert_eq!(request.user.as_deref(), Some("alice"));
    assert_eq!(request.litellm_trace_id.as_deref(), Some("trace-1"));
    assert_eq!(
        request.metadata.as_ref().and_then(|map| map.get("k")),
        Some(&GuardrailValue::Text("v".to_owned()))
    );
    assert_eq!(request.mcp_tool_name.as_deref(), Some("search"));
    assert_eq!(request.name.as_deref(), Some("args-name"));
    assert!(matches!(request.arguments, Some(GuardrailValue::Object(_))));
    assert_eq!(
        request.mcp_arguments,
        Some(GuardrailValue::Text("raw".to_owned()))
    );
    assert_eq!(request.mcp_server_name.as_deref(), Some("srv"));
    assert_eq!(request.server_name.as_deref(), Some("sname"));
    assert_eq!(request.server_id.as_deref(), Some("sid"));
    assert_eq!(
        request
            .proxy_server_request
            .as_ref()
            .and_then(|proxy| proxy.url.as_deref()),
        Some("http://proxy/v1/messages")
    );
    assert_eq!(request.instructions.as_deref(), Some("be nice"));
    assert!(matches!(
        request.input,
        Some(ResponsesInput::Text(ref text)) if text == "hello"
    ));
}

#[test]
fn inspect_panw_convert_reads_logging_data() {
    let source: Object = serde_json::from_str(r#"{"model":"data-model"}"#).unwrap();
    let mut litellm_params = BTreeMap::new();
    litellm_params.insert(
        "call_type".to_owned(),
        GuardrailValue::Text("completion".to_owned()),
    );
    litellm_params.insert(
        "litellm_call_id".to_owned(),
        GuardrailValue::Text("log-call".to_owned()),
    );
    let mut model_call_params = BTreeMap::new();
    model_call_params.insert(
        "metadata".to_owned(),
        serde_json::from_str(r#"{"user_api_key_user_id":"user-1"}"#).unwrap(),
    );
    let target = GuardrailLogTarget {
        litellm_params: Some(litellm_params),
        model_call_params: Some(model_call_params),
    };
    let logging = convert::logging_object(&source, Some(&target));
    assert_eq!(logging.litellm_call_id.as_deref(), Some("log-call"));
    assert_eq!(logging.model.as_deref(), Some("data-model"));
    assert_eq!(logging.call_type.as_deref(), Some("completion"));
    let metadata = logging
        .model_call_details
        .as_ref()
        .and_then(|details| details.litellm_params.as_ref())
        .and_then(|params| params.metadata.as_ref())
        .and_then(|map| map.get("user_api_key_user_id"));
    assert_eq!(metadata, Some(&GuardrailValue::Text("user-1".to_owned())));
    let bare = convert::logging_object(&source, None);
    assert_eq!(bare.model.as_deref(), Some("data-model"));
    assert_eq!(bare.call_type, None);
}

#[test]
fn inspect_panw_write_request_data_updates_present_fields_only() {
    let mut data: Object =
        serde_json::from_str(r#"{"keep":true,"model":"old","litellm_call_id":"old-call"}"#)
            .unwrap();
    let mut request = RequestData::default();
    request.litellm_call_id = Some("new-call".to_owned());
    request.metadata = Some(BTreeMap::from([(
        "scan".to_owned(),
        GuardrailValue::Text("yes".to_owned()),
    )]));
    request.arguments = Some(GuardrailValue::Text("args".to_owned()));

    convert::write_request_data(&mut data, &request);

    assert_eq!(data.get("keep"), Some(&GuardrailValue::Boolean(true)));
    assert_eq!(
        data.get("model"),
        Some(&GuardrailValue::Text("old".to_owned()))
    );
    assert_eq!(
        data.get("litellm_call_id"),
        Some(&GuardrailValue::Text("new-call".to_owned()))
    );
    assert!(matches!(
        data.get("metadata"),
        Some(GuardrailValue::Object(_))
    ));
    assert_eq!(
        data.get("arguments"),
        Some(&GuardrailValue::Text("args".to_owned()))
    );
    assert!(!data.contains_key("mcp_arguments"));
}

#[test]
fn inspect_panw_merge_inputs_restores_tool_calls_and_texts() {
    let (original, scanned) = panw_merge_fixture();
    let mut merged = convert::merge_inputs(original, &scanned);
    assert_eq!(merged.texts, Some(vec!["masked".to_owned()]));
    let calls = merged.tool_calls.take().unwrap();
    let GuardrailValue::Object(first) = &calls[0] else {
        panic!("first call should be an object");
    };
    let Some(GuardrailValue::Object(first_function)) = first.get("function") else {
        panic!("first function");
    };
    assert_eq!(
        first_function.get("arguments"),
        Some(&GuardrailValue::Text(r#"{"q":"new"}"#.to_owned()))
    );
    let GuardrailValue::Object(second) = &calls[1] else {
        panic!("second call should be an object");
    };
    let Some(GuardrailValue::Object(second_function)) = second.get("function") else {
        panic!("second function");
    };
    assert_eq!(
        second_function.get("arguments"),
        Some(&GuardrailValue::Text(r#"{"q":"new"}"#.to_owned()))
    );
    let GuardrailValue::Object(third) = &calls[2] else {
        panic!("third call should be an object");
    };
    let Some(GuardrailValue::Object(third_function)) = third.get("function") else {
        panic!("third function");
    };
    assert!(matches!(
        third_function.get("arguments"),
        Some(GuardrailValue::Object(_))
    ));
    assert_eq!(calls[3], GuardrailValue::Text("raw-call".to_owned()));
}

#[test]
fn inspect_panw_merge_inputs_keeps_absent_and_empty_shapes() {
    let (_, scanned) = panw_merge_fixture();
    let mut absent = api_inputs(None, None);
    absent.tool_calls = None;
    let absent_merged = convert::merge_inputs(absent, &scanned);
    assert!(absent_merged.texts.is_some());
    assert!(absent_merged.tool_calls.is_none());
    let empty = Inputs {
        texts: Vec::new(),
        structured_messages: Vec::new(),
        tool_calls: Vec::new(),
        model: None,
    };
    assert!(
        convert::merge_inputs(api_inputs(None, None), &empty)
            .texts
            .is_none()
    );
}

#[test]
fn inspect_panw_merge_response_masks_content_tool_calls_and_function_call() {
    let model = masking_model();
    let mut target: GuardrailValue = serde_json::from_str(
        r#"{"choices":[{"message":{"content":"secret","tool_calls":[{"function":{"name":"pay","arguments":"{\"card\":\"4111\"}"}}],"function_call":{"name":"pay","arguments":"{\"card\":\"4111\"}"}}}]}"#,
    )
    .unwrap();
    masking::merge_response(&mut target, &model).unwrap();
    let message = masked_message(&target);
    assert_eq!(
        message.get("content"),
        Some(&GuardrailValue::Text("MASKED".to_owned()))
    );
    let Some(GuardrailValue::Array(calls)) = message.get("tool_calls") else {
        panic!("tool calls");
    };
    let Some(GuardrailValue::Object(call)) = calls.first() else {
        panic!("call");
    };
    let Some(GuardrailValue::Object(function)) = call.get("function") else {
        panic!("function");
    };
    assert_eq!(
        function.get("arguments"),
        Some(&GuardrailValue::Text(r#"{"card":"XXXX"}"#.to_owned()))
    );
    let Some(GuardrailValue::Object(function_call)) = message.get("function_call") else {
        panic!("function call");
    };
    assert_eq!(
        function_call.get("arguments"),
        Some(&GuardrailValue::Text(r#"{"card":"XXXX"}"#.to_owned()))
    );
}

#[test]
fn inspect_panw_merge_response_ignores_non_object_and_missing_choices() {
    let model = masking_model();
    let mut non_object = GuardrailValue::Text("unchanged".to_owned());
    masking::merge_response(&mut non_object, &model).unwrap();
    assert_eq!(non_object, GuardrailValue::Text("unchanged".to_owned()));
    let mut without_choices: GuardrailValue = serde_json::from_str(r#"{"id":"c1"}"#).unwrap();
    masking::merge_response(&mut without_choices, &model).unwrap();
    let GuardrailValue::Object(remaining) = &without_choices else {
        panic!("without_choices remains an object");
    };
    assert_eq!(
        remaining.get("id"),
        Some(&GuardrailValue::Text("c1".to_owned()))
    );
}

#[test]
fn inspect_panw_errors_map_unified_and_object_failures() {
    let detail = IndexMap::from([(
        "error".to_owned(),
        GuardrailValue::Text("blocked".to_owned()),
    )]);
    let mapped = errors::object_failure(418_u16, &detail);
    assert!(matches!(
        mapped,
        GuardrailFailure::HttpObject { status: 418_u16, detail: ref actual } if actual == &detail
    ));
    let missing = errors::unified_failure(&UnifiedError::McpArgumentsMissing);
    let GuardrailFailure::HttpObject {
        status: missing_status,
        detail: missing_detail,
    } = missing
    else {
        panic!("expected an object failure");
    };
    assert_eq!(missing_status, 400_u16);
    let Some(GuardrailValue::Object(missing_body)) = missing_detail.get("error") else {
        panic!("expected an error body");
    };
    assert_eq!(
        missing_body.get("code"),
        Some(&GuardrailValue::Text("panw_prisma_airs_blocked".to_owned()))
    );
    assert_eq!(
        missing_body.get("type"),
        Some(&GuardrailValue::Text("guardrail_violation".to_owned()))
    );
    let encode_source = serde_json::from_str::<i32>("not json").unwrap_err();
    let encode = errors::unified_failure(&UnifiedError::Encode(encode_source));
    assert!(matches!(
        encode,
        GuardrailFailure::Http { status: 500_u16, detail: ref failure_detail }
            if failure_detail == "the PANW Prisma AIRS tool event could not be encoded"
    ));
}

#[test]
fn inspect_panw_errors_map_scan_http_failure() {
    let http = UnifiedError::Scan(GuardrailHttpError {
        status: 403_u16,
        detail: Box::new(ErrorDetail {
            error: ErrorBody {
                action: None,
                scan_fields: IndexMap::new(),
                message: "denied".to_owned(),
                kind: ErrorType::GuardrailViolation,
                code: ErrorCode::PanwPrismaAirsBlocked,
                guardrail: "guard-panw".to_owned(),
                category: "pii".to_owned(),
            },
        }),
    });
    let denied = errors::unified_failure(&http);
    let GuardrailFailure::HttpObject {
        status: denied_status,
        detail: denied_detail,
    } = denied
    else {
        panic!("expected an object failure");
    };
    assert_eq!(denied_status, 403_u16);
    let Some(GuardrailValue::Object(denied_body)) = denied_detail.get("error") else {
        panic!("expected an error body");
    };
    assert_eq!(
        denied_body.get("message"),
        Some(&GuardrailValue::Text("denied".to_owned()))
    );
}

#[test]
fn inspect_purview_timeout_duration_checks_bounds() {
    assert_eq!(
        timeout_duration(2.5_f64).unwrap(),
        Duration::from_millis(2500_u64)
    );
    let negative = timeout_duration(-1.0_f64).unwrap_err();
    assert!(matches!(
        negative,
        InspectVendorError::Timeout("timeout", _)
    ));
    assert!(negative.skips_startup());
    let nan = timeout_duration(f64::NAN).unwrap_err();
    assert!(matches!(nan, InspectVendorError::Timeout("timeout", _)));
    let infinite = timeout_duration(f64::INFINITY).unwrap_err();
    assert!(matches!(
        infinite,
        InspectVendorError::Timeout("timeout", _)
    ));
}

#[test]
fn inspect_purview_identity_and_call_type_helpers() {
    assert_eq!(identity_of(None).user_id, None);
    assert_eq!(identity_of(None).end_user_id, None);
    let credential = key(r#"{"user_id":"user-1","end_user_id":"end-1"}"#);
    let identity = identity_of(Some(&credential));
    assert_eq!(identity.user_id, Some("user-1"));
    assert_eq!(identity.end_user_id, Some("end-1"));

    assert!(matches!(
        parse_call_type("completion"),
        Some(CallType::Completion)
    ));
    assert!(matches!(
        parse_call_type("anthropic_messages"),
        Some(CallType::AnthropicMessages)
    ));
    assert_eq!(parse_call_type("not_a_call_type"), None);
    assert_eq!(parse_call_type(""), None);
}

#[test]
fn inspect_purview_hook_failure_maps_http_and_record_errors() {
    let detail = IndexMap::from([(
        "error".to_owned(),
        GuardrailValue::Text("blocked".to_owned()),
    )]);
    let failure = hook_failure(PurviewHookError::Http(Box::new(PurviewDlpHttpError {
        status: 403_u16,
        detail: detail.clone(),
        retry_after: Some("5".to_owned()),
    })));
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 403_u16, detail: ref actual } if actual == &detail
    ));

    let record = hook_failure(PurviewHookError::Record {
        source: Box::new(GuardrailRecordError::MessagesShape {
            call_type: "completion".to_owned(),
        }),
    });
    assert!(matches!(
        record,
        GuardrailFailure::Other(ref text)
            if text == "the Purview DLP guardrail record could not be written"
    ));
}

#[test]
fn inspect_hook_overrides_helper() {
    let none = overrides(0_u8);
    assert_eq!(none, HookOverrides::default());
    let apply = overrides(APPLY);
    assert!(apply.apply_guardrail);
    assert!(!apply.request.pre_call);
    assert!(!apply.request.moderation);
    assert!(!apply.post_call.success);
    assert!(!apply.streaming.iterator);
    let request = overrides(PRE | MOD);
    assert!(!request.apply_guardrail);
    assert!(request.request.pre_call);
    assert!(request.request.moderation);
    assert!(!request.post_call.success);
    assert!(!request.streaming.iterator);
    let stream = overrides(POST | STREAM);
    assert!(stream.post_call.success);
    assert!(stream.streaming.iterator);
    assert!(!stream.request.pre_call);
    assert_eq!(overrides(APPLY | PRE | MOD | POST | STREAM), {
        let mut all = APPLY_ONLY;
        all.apply_guardrail = true;
        all.request.pre_call = true;
        all.request.moderation = true;
        all.post_call.success = true;
        all.streaming.iterator = true;
        all
    });
}

#[test]
fn inspect_log_field_and_value_helpers() {
    let data: Object = serde_json::from_str(r#"{"k":"from-data"}"#).unwrap();
    let log = GuardrailLogTarget {
        litellm_params: Some(BTreeMap::from([(
            "k".to_owned(),
            GuardrailValue::Text("params".to_owned()),
        )])),
        model_call_params: Some(BTreeMap::from([(
            "k".to_owned(),
            GuardrailValue::Text("detail".to_owned()),
        )])),
    };
    assert_eq!(
        log_field(&data, Some(&log), &["k"]).as_deref(),
        Some("from-data")
    );
    assert_eq!(
        log_field(&BTreeMap::new(), Some(&log), &["k"]).as_deref(),
        Some("params")
    );
    assert_eq!(text_value(&GuardrailValue::Text("x".to_owned())), Some("x"));
    assert_eq!(text_value(&GuardrailValue::Boolean(true)), None);
    assert!(object_value(&GuardrailValue::Object(BTreeMap::new())).is_some());
    assert!(object_value(&GuardrailValue::Text("x".to_owned())).is_none());
}

#[test]
fn inspect_log_field_detail_and_missing_keys() {
    let data: Object = serde_json::from_str(r#"{"k":"from-data"}"#).unwrap();
    let detail_only = GuardrailLogTarget {
        litellm_params: None,
        model_call_params: Some(BTreeMap::from([
            ("k".to_owned(), GuardrailValue::Text("detail".to_owned())),
            (
                "only_detail".to_owned(),
                GuardrailValue::Text("d".to_owned()),
            ),
        ])),
    };
    assert_eq!(
        log_field(
            &BTreeMap::new(),
            Some(&detail_only),
            &["missing", "only_detail"]
        )
        .as_deref(),
        Some("d")
    );
    assert_eq!(
        log_field(&BTreeMap::new(), Some(&detail_only), &["k"]).as_deref(),
        Some("detail")
    );
    assert_eq!(log_field(&data, None, &["k"]), None);
    assert_eq!(log_field(&data, Some(&detail_only), &[]), None);
    assert_eq!(log_field(&data, Some(&detail_only), &["missing"]), None);
}

#[test]
fn inspect_build_errors_skip_startup_like_the_class_rule() {
    assert!(!InspectVendorError::CiscoMissingSecrets.skips_startup());
    let missing_panw = InspectVendorError::Panw(PanwConstructError::MissingApiKey);
    assert!(missing_panw.skips_startup());
    assert!(!missing_panw.to_string().is_empty());
    assert!(InspectVendorError::InvalidParam("field", "detail".to_owned()).skips_startup());
    assert!(
        InspectVendorError::StraikerSettings(StraikerSettingsError::EmptyApiKey).skips_startup()
    );
    let timeout_source = Duration::try_from_secs_f64(-1.0_f64).unwrap_err();
    assert!(InspectVendorError::Timeout("timeout", timeout_source).skips_startup());
}

#[tokio::test]
async fn inspect_build_errors_reach_class_build_error_for_each_vendor() {
    let cisco = callback_for(
        "cisco",
        r#"{"guardrail":"cisco_ai_defense","mode":"pre_call"}"#,
    )
    .await;
    let Err(cisco_error) = LiveGuardrail::build(&cisco, &ports()) else {
        panic!("missing Cisco key must fail");
    };
    assert!(matches!(
        &cisco_error,
        ClassBuildError::InspectVendor(InspectVendorError::CiscoMissingSecrets)
    ));
    assert!(!cisco_error.skips_startup());

    let panw = callback_for(
        "panw",
        r#"{"guardrail":"panw_prisma_airs","mode":"pre_call"}"#,
    )
    .await;
    let Err(panw_error) = LiveGuardrail::build(&panw, &ports()) else {
        panic!("missing PANW key must fail");
    };
    assert!(matches!(
        &panw_error,
        ClassBuildError::InspectVendor(InspectVendorError::Panw(PanwConstructError::MissingApiKey))
    ));
    assert!(panw_error.skips_startup());
}

#[tokio::test]
async fn inspect_build_errors_reject_invalid_panw_parameter() {
    let panw_invalid = callback_for(
        "panw-bad",
        r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"k","mask_on_block":"yes"}"#,
    )
    .await;
    let Err(panw_invalid_error) = LiveGuardrail::build(&panw_invalid, &ports()) else {
        panic!("invalid PANW param must fail");
    };
    assert!(matches!(
        &panw_invalid_error,
        ClassBuildError::InspectVendor(InspectVendorError::InvalidParam("mask_on_block", _))
    ));
    assert!(panw_invalid_error.skips_startup());
}

#[tokio::test]
async fn inspect_build_errors_reject_negative_timeouts() {
    let purview = callback_for(
        "purview-timeout",
        r#"{"guardrail":"microsoft_purview","mode":"pre_call","tenant_id":"t","client_id":"c","client_secret":"s","timeout":-1}"#,
    )
    .await;
    let Err(purview_error) = LiveGuardrail::build(&purview, &ports()) else {
        panic!("negative Purview timeout must fail");
    };
    assert!(matches!(
        &purview_error,
        ClassBuildError::InspectVendor(InspectVendorError::Timeout("timeout", _))
    ));
    assert!(purview_error.skips_startup());

    let straiker = callback_for(
        "straiker-timeout",
        r#"{"guardrail":"straiker","mode":"pre_call","api_key":"sk_live_test","timeout":-1}"#,
    )
    .await;
    let Err(straiker_error) = LiveGuardrail::build(&straiker, &ports()) else {
        panic!("negative Straiker timeout must fail");
    };
    assert!(matches!(
        &straiker_error,
        ClassBuildError::InspectVendor(InspectVendorError::StraikerSettings(
            StraikerSettingsError::Timeout { value }
        )) if *value == -1.0_f64
    ));
    assert!(straiker_error.skips_startup());
}

#[test]
fn inspect_purview_initialize_requires_tenant_and_secret() {
    let missing_tenant = initialize_purview(
        &params(r#"{"guardrail":"microsoft_purview","mode":"pre_call","client_id":"c","client_secret":"s"}"#),
        Some("guard-purview"),
    )
    .unwrap_err();
    assert!(!missing_tenant.to_string().is_empty());

    let args = initialize_purview(
        &params(r#"{"guardrail":"microsoft_purview","mode":"pre_call","tenant_id":"t","client_id":"c","client_secret":"s","timeout":2.5,"purview_app_name":"app","user_id_field":"uid"}"#),
        Some("guard-purview"),
    )
    .unwrap();
    assert_eq!(args.tenant_id, "t");
    assert_eq!(args.purview_app_name, "app");
    assert_eq!(args.user_id_field, "uid");
    assert_eq!(args.timeout, Some(2.5_f64));
    assert!(matches!(args.event_hook, LitellmParamsMode::One(_)));
    assert!(!args.default_on);
}

#[test]
fn inspect_straiker_initialize_and_defaults() {
    let args = initialize_straiker(
        &params(r#"{"guardrail":"straiker","mode":"pre_call","api_key":"sk_live_test"}"#),
        Some("guard-straiker"),
    )
    .unwrap();
    assert_eq!(args.name, "guard-straiker");
    assert_eq!(args.api_base, "https://api.prod.straiker.ai");
    assert_eq!(args.api_key.expose_secret(), "sk_live_test");
    let resolved = StraikerSettings::resolve(&args).unwrap();
    assert_eq!(
        resolved.webhook_url(),
        "https://api.prod.straiker.ai/api/v1/detect/webhook"
    );
    assert_eq!(resolved.guardrail_name, "guard-straiker");
}

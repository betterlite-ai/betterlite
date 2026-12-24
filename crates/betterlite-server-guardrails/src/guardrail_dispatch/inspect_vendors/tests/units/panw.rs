use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::panw_prisma_airs::FallbackAction as PanwFallback;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::panw_prisma_airs::construct::ConstructError as PanwConstructError;
use betterlite_guardrails::panw_prisma_airs::error_detail::{
    ErrorBody, ErrorCode, ErrorDetail, ErrorType, GuardrailHttpError,
};
use betterlite_guardrails::panw_prisma_airs::tool_scan::{ToolCall, ToolFunction};
use betterlite_guardrails::prisma_airs::error::UnifiedError;
use betterlite_guardrails::prisma_airs::inputs::Inputs;
use betterlite_guardrails::prisma_airs::request_data::{RequestData, ResponsesInput};
use betterlite_guardrails::prisma_airs_masking::Response as MaskingResponse;
use betterlite_guardrails::third_party_init_b::panw::{
    PanwFolderArgs, SetParam, initialize_panw_prisma_airs,
};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::super::panw::config::resolve as panw_resolve;
use super::super::super::panw::{convert, errors, masking};
use super::super::test_ports::{api_inputs, one_mode};
use super::{environment, params};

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

fn masked_message(target: &GuardrailValue) -> &BTreeMap<String, GuardrailValue> {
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
    assert_eq!(configured.fallback_on_error, PanwFallback::Allow);
    assert_eq!(configured.timeout.to_bits(), 15.0_f64.to_bits());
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
    assert_eq!(configured.timeout.to_bits(), 3.0_f64.to_bits());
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
    assert_eq!(configured.timeout.to_bits(), 10.0_f64.to_bits());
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
    assert_eq!(configured.timeout.to_bits(), 7.5_f64.to_bits());
}

#[test]
fn inspect_panw_convert_reads_request_data() {
    let data: Object = serde_json::from_str(
        r#"{"litellm_call_id":"call-1","model":"gpt-4o","user":"alice","litellm_trace_id":"trace-1","metadata":{"k":"v"},"mcp_tool_name":"search","name":"args-name","arguments":{"q":"x"},"mcp_arguments":"raw","mcp_server_name":"srv","server_name":"sname","server_id":"sid","proxy_server_request":{"url":"http://proxy/v1/messages"},"instructions":"be nice","input":"hello"}"#,
    )
    .unwrap();
    let request = convert::request_data(&data);
    assert_request_identity(&request);
    assert_request_fields(&request);
}

fn assert_request_identity(request: &RequestData) {
    assert_eq!(request.litellm_call_id.as_deref(), Some("call-1"));
    assert_eq!(request.model.as_deref(), Some("gpt-4o"));
    assert_eq!(request.user.as_deref(), Some("alice"));
    assert_eq!(request.litellm_trace_id.as_deref(), Some("trace-1"));
}

fn assert_request_fields(request: &RequestData) {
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
        &request.input,
        Some(ResponsesInput::Text(text)) if text == "hello"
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
    let request = panw_scanned_request();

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

fn panw_scanned_request() -> RequestData {
    RequestData {
        litellm_call_id: Some("new-call".to_owned()),
        model: None,
        user: None,
        litellm_trace_id: None,
        metadata: Some(BTreeMap::from([(
            "scan".to_owned(),
            GuardrailValue::Text("yes".to_owned()),
        )])),
        mcp_tool_name: None,
        name: None,
        arguments: Some(GuardrailValue::Text("args".to_owned())),
        mcp_arguments: None,
        mcp_server_name: None,
        server_name: None,
        server_id: None,
        proxy_server_request: None,
        instructions: None,
        input: None,
    }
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
        &mapped,
        GuardrailFailure::HttpObject { status: 418_u16, detail: actual } if actual == &detail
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
        &encode,
        GuardrailFailure::Http { status: 500_u16, detail: failure_detail }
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

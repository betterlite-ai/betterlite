#![cfg(test)]

use super::super::builtin_kinds::bedrock::aws_optional_params;
use super::super::builtin_kinds::bedrock_assembly;
use super::super::builtin_kinds::bedrock_blocks;
use super::super::builtin_kinds::bedrock_convert;
use super::super::builtin_kinds::bedrock_stream;
use super::super::builtin_kinds::bedrock_stream::RouteView;
use super::super::builtin_kinds::scan_cache::{SCAN_CACHE_TTL_SECONDS, UsageScanCache};
use super::super::tests::{install, runtime, test_ports::ports};
use super::super::{classes::GuardrailClasses, live::LiveGuardrail};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use axum::Router;
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_bedrock::guardrail_hooks::chunks::StreamChunk;
use betterlite_bedrock::guardrail_hooks::errors::{BlockedChat, BlockedMessage};
use betterlite_bedrock::guardrail_hooks::errors::{HookFailure, ModifyFailure};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_translation::BedrockGuardrailConfigModel;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::{RouteCatalog, RouteEntry};
use betterlite_guardrails::anthropic_sse::is_raw_sse_stream::is_raw_sse_stream;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::builtin_error::BuiltinBuildError;
use betterlite_guardrails::guardrail_scan_cache::ScanCacheStore as _;
use betterlite_prompts::response_tool_calls::structured::RouteCallTypes as _;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

async fn live(id: &str, params: &str) -> Arc<LiveGuardrail> {
    let (held, store) = runtime(ports());
    install(&held, id, params).await;
    GuardrailClasses::new(held, store).live(id).await.unwrap()
}

fn assert_vendor(
    live: &LiveGuardrail,
    class_name: &str,
    pre: bool,
    moderation: bool,
    post: bool,
    stream: bool,
    apply: bool,
) {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    assert_eq!(hook.class_name(), class_name);
    let overrides = live.overrides();
    assert_eq!(overrides.request.pre_call, pre);
    assert_eq!(overrides.request.moderation, moderation);
    assert_eq!(overrides.post_call.success, post);
    assert_eq!(overrides.streaming.iterator, stream);
    assert_eq!(overrides.apply_guardrail, apply);
}

#[tokio::test]
async fn builtin_bedrock_builds_with_its_five_hooks() {
    let guardrail = live(
        "bedrock",
        r#"{"guardrail":"bedrock","mode":"pre_call","guardrailIdentifier":"identifier","guardrailVersion":"1"}"#,
    )
    .await;
    assert_vendor(&guardrail, "BedrockGuardrail", true, true, true, true, true);
}

#[test]
fn builtin_bedrock_preserves_aws_parameters_for_transport() {
    let config: BedrockGuardrailConfigModel = serde_json::from_str(
        r#"{"aws_access_key_id":"access-key","aws_role_name":"role","aws_profile_name":"profile"}"#,
    )
    .unwrap();
    let optional = aws_optional_params(&config).unwrap();
    assert_eq!(
        optional.0.get("aws_access_key_id"),
        Some(&GuardrailValue::Text("access-key".to_owned()))
    );
    assert_eq!(
        optional.0.get("aws_role_name"),
        Some(&GuardrailValue::Text("role".to_owned()))
    );
    assert_eq!(
        optional.0.get("aws_profile_name"),
        Some(&GuardrailValue::Text("profile".to_owned()))
    );
}

#[test]
fn builtin_bedrock_route_view_reads_catalog_call_types() {
    let catalog = RouteCatalog {
        source: "fixture".to_owned(),
        call_types: vec![CallType::Completion],
        routes: vec![RouteEntry {
            route: "/v1/chat/completions".to_owned(),
            call_types: vec![CallType::Completion],
        }],
    };
    let routes = RouteView(&catalog);
    assert_eq!(
        routes.call_types_for_route("/v1/chat/completions"),
        Some(vec![CallType::Completion])
    );
    assert_eq!(routes.call_types_for_route("/unknown"), None);
}

#[test]
fn builtin_build_errors_skip_startup() {
    let error = BuiltinBuildError::BedrockTimeout {
        seconds: f64::NAN,
        source: Duration::try_from_secs_f64(f64::NAN).unwrap_err(),
    };
    assert!(ClassBuildError::Builtin(error).skips_startup());
    assert!(!ClassBuildError::MissingId.skips_startup());
}

#[tokio::test]
async fn builtin_bedrock_blocks_a_flagged_prompt_through_its_production_runtime() {
    let server = fixture_server(BEDROCK_BLOCK_RESPONSE).await;
    let guardrail = live(
        "bedrock-http",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"pre_call","default_on":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    let failure = guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect_err("Bedrock blocks a flagged prompt");
    assert!(matches!(failure, GuardrailFailure::ModifyResponse(_)));
}

async fn bedrock_authorization(region_variable: &str, region: &str) -> String {
    let server = fixture_server(BEDROCK_BLOCK_RESPONSE).await;
    let mut class_ports = ports();
    class_ports.environment = Arc::new(BTreeMap::from([
        (
            "AWS_BEDROCK_RUNTIME_ENDPOINT".to_owned(),
            server.base.clone(),
        ),
        (region_variable.to_owned(), region.to_owned()),
    ]));
    let (held, store) = runtime(class_ports);
    install(
        &held,
        "bedrock-env",
        r#"{"guardrail":"bedrock","mode":"pre_call","default_on":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"}"#,
    )
    .await;
    let guardrail = GuardrailClasses::new(held, store)
        .live("bedrock-env")
        .await
        .unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    let failure = guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect_err("Bedrock blocks a flagged prompt");
    assert!(matches!(failure, GuardrailFailure::ModifyResponse(_)));
    assert_eq!(server.requests(), 1);
    server.authorizations().join("\n")
}

#[tokio::test]
async fn builtin_bedrock_reads_its_endpoint_and_region_from_the_environment() {
    let authorization = bedrock_authorization("AWS_REGION_NAME", "eu-west-1").await;
    assert!(authorization.contains("/eu-west-1/"));
    let from_region = bedrock_authorization("AWS_REGION", "ap-south-1").await;
    assert!(from_region.contains("/ap-south-1/"));
}

#[tokio::test]
async fn builtin_bedrock_skips_a_disabled_guardrail_before_transport() {
    let server = fixture_server(BEDROCK_BLOCK_RESPONSE).await;
    let guardrail = live(
        "bedrock-disabled",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"pre_call","guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    assert!(matches!(
        guardrail.pre_call(&caller, &mut data, "completion").await,
        Ok(PreCallOutcome::Unchanged)
    ));
    assert_eq!(server.requests(), 0);
}

#[tokio::test]
async fn builtin_bedrock_blocks_a_flagged_prompt_in_moderation() {
    let server = fixture_server(BEDROCK_BLOCK_RESPONSE).await;
    let guardrail = live(
        "bedrock-moderation",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"during_call","default_on":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let mut data = lakera_data();
    let failure = guardrail
        .moderation(None, &mut data, "completion")
        .await
        .expect_err("Bedrock moderation blocks a flagged prompt");
    assert!(matches!(failure, GuardrailFailure::ModifyResponse(_)));
}

#[tokio::test]
async fn builtin_bedrock_masks_a_flagged_prompt_through_its_production_runtime() {
    let server = fixture_server(
        r#"{"action":"NONE","outputs":[{"text":"sanitized prompt"}],"usage":{"textUnits":1}}"#,
    )
    .await;
    let guardrail = live(
        "bedrock-mask",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"pre_call","default_on":true,"mask_request_content":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect("the passing scan returns the masked request");
    let GuardrailValue::Array(messages) = data.get("messages").unwrap() else {
        panic!("the request messages remain an array");
    };
    let GuardrailValue::Object(message) = messages.first().unwrap() else {
        panic!("the request message remains an object");
    };
    assert_eq!(
        message.get("content"),
        Some(&GuardrailValue::Text("sanitized prompt".to_owned()))
    );
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        panic!("the Bedrock scan records its applied guardrail in request metadata");
    };
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "guard-bedrock-mask".to_owned(),
        )]))
    );
}

#[tokio::test]
async fn builtin_bedrock_masks_a_response_through_its_production_runtime() {
    let server = fixture_server(
        r#"{"action":"NONE","outputs":[{"text":"sanitized response"}],"usage":{"textUnits":1}}"#,
    )
    .await;
    let guardrail = live(
        "bedrock-response-mask",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"post_call","default_on":true,"mask_response_content":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let mut data = lakera_data();
    let mut response: GuardrailValue = serde_json::from_str(
        r#"{"id":"response-id","model":"model","choices":[{"message":{"role":"assistant","content":"original response"}}]}"#,
    )
    .unwrap();
    let updated = guardrail
        .post_call_success(None, &mut data, Some(&mut response))
        .await
        .expect("the response scan succeeds");
    assert_eq!(updated.as_ref(), Some(&response));
    assert!(matches!(
        &response,
        GuardrailValue::Object(fields)
            if matches!(fields.get("choices"), Some(GuardrailValue::Array(choices))
                if matches!(choices.first(), Some(GuardrailValue::Object(choice))
                    if matches!(choice.get("message"), Some(GuardrailValue::Object(message))
                        if message.get("content") == Some(&GuardrailValue::Text("sanitized response".to_owned())))))
    ));
}

#[tokio::test]
async fn builtin_bedrock_scan_cache_round_trips_hashes_with_litellm_ttl() {
    let cache = UsageScanCache {
        cache: ports().usage_cache,
    };
    let hashes = vec!["first-hash".to_owned(), "second-hash".to_owned()];
    cache
        .set(
            "guardrail_scanned_texts:bedrock:session",
            hashes.clone(),
            SCAN_CACHE_TTL_SECONDS,
        )
        .await
        .unwrap();
    assert_eq!(
        cache
            .get("guardrail_scanned_texts:bedrock:session")
            .await
            .unwrap(),
        Some(hashes)
    );
    assert_eq!(SCAN_CACHE_TTL_SECONDS, 86_400_i64);
}

#[tokio::test]
async fn builtin_bedrock_skips_a_session_text_already_scanned() {
    let server = fixture_server(r#"{"action":"NONE","usage":{"textUnits":1}}"#).await;
    let guardrail = live(
        "bedrock-cache-hit",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"pre_call","only_scan_new_messages":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let LiveGuardrail::Vendor(hook) = guardrail.as_ref() else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    let mut data = BTreeMap::from([(
        "litellm_session_id".to_owned(),
        GuardrailValue::Text("session-1".to_owned()),
    )]);
    let mut inputs = GuardrailApiInputs::default();
    inputs.texts = Some(vec!["repeat this text".to_owned()]);
    hook.apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    hook.apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(server.requests(), 1);
}

#[test]
fn builtin_bedrock_conversion_helpers_keep_wire_shapes_and_time() {
    let view: GuardrailValue = serde_json::from_str(
        r#"{"id":"chatcmpl-helper","model":"model-helper","choices":[{"message":{"content":"assembled text"},"finish_reason":"stop"}]}"#,
    )
    .unwrap();
    assert_eq!(
        bedrock_convert::convert::<ResponseRecord, _>(&view)
            .unwrap()
            .id,
        "chatcmpl-helper"
    );
    assert_eq!(
        bedrock_assembly::model_response_text_of(&view),
        "assembled text"
    );
    let mut settings = GuardrailSettings::default();
    settings.guardrail_name = Some("bedrock-test".to_owned());
    let base = GuardrailBase::new(settings, false).unwrap();
    let request = BTreeMap::from([(
        "model".to_owned(),
        GuardrailValue::Text("request-model".to_owned()),
    )]);
    let failure = bedrock_convert::hook_to_guardrail(
        HookFailure::ModifyResponse(Box::new(ModifyFailure {
            message: "blocked".to_owned(),
            model: None,
            original_response: Some(GuardrailValue::Text("original".to_owned())),
        })),
        &base,
        &request,
    );
    assert!(matches!(failure, GuardrailFailure::ModifyResponse(info)
        if info.model == "request-model"
            && info.guardrail_name.as_deref() == Some("bedrock-test")
            && info.original_response == Some(GuardrailValue::Text("original".to_owned()))));
    assert!(matches!(
        bedrock_convert::guardrail_to_hook(GuardrailFailure::Http {
            status: 429,
            detail: "retry".to_owned(),
        }),
        HookFailure::Rejected { status: 429, detail: GuardrailValue::Text(detail) } if detail == "retry"
    ));
    assert!(matches!(
        bedrock_convert::hook_to_guardrail(
            HookFailure::Rejected {
                status: 422,
                detail: GuardrailValue::Object(BTreeMap::from([(
                    "message".to_owned(),
                    GuardrailValue::Text("invalid request".to_owned()),
                )])),
            },
            &base,
            &request,
        ),
        GuardrailFailure::HttpObject { status: 422, detail } if detail.contains_key("message")
    ));
    assert!(matches!(
        bedrock_convert::hook_to_guardrail(
            HookFailure::Failed { message: "transport failed".to_owned() },
            &base,
            &request,
        ),
        GuardrailFailure::Http { status: 500, detail } if detail == "transport failed"
    ));
    assert_eq!(
        bedrock_convert::epoch_seconds(UNIX_EPOCH + Duration::from_secs(41)),
        41_i64
    );
    assert_eq!(
        bedrock_convert::epoch_seconds(UNIX_EPOCH - Duration::from_secs(1)),
        0_i64
    );
    let json = GuardrailValue::Text("chunk".to_owned());
    assert_eq!(
        bedrock_convert::item_chunk(bedrock_convert::chunk_item(
            StreamChunk::Json(json.clone(),)
        )),
        StreamChunk::Json(json)
    );
    let bytes = vec![1_u8, 2_u8];
    assert_eq!(
        bedrock_convert::item_chunk(bedrock_convert::chunk_item(StreamChunk::Bytes(
            bytes.clone(),
        ))),
        StreamChunk::Bytes(bytes)
    );
}

#[tokio::test]
async fn builtin_bedrock_stream_helpers_assemble_and_replay_chat_and_anthropic_sse() {
    let chat_chunks = vec![
        StreamChunk::Json(serde_json::from_str(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hello"}}]}"#,
        ).unwrap()),
        StreamChunk::Json(serde_json::from_str(
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
        ).unwrap()),
    ];
    let assembled = bedrock_assembly::assemble(&chat_chunks, false, 1_700_000_000)
        .await
        .unwrap();
    assert_eq!(
        bedrock_assembly::model_response_text_of(&assembled),
        "hello"
    );
    let replayed = bedrock_assembly::reassemble_sse(&assembled).unwrap();
    assert!(
        replayed
            .iter()
            .any(|frame| { String::from_utf8_lossy(frame).contains("hello") })
    );

    let frames = [
        r#"{"type":"message_start","message":{"id":"msg-1","type":"message","role":"assistant","model":"claude","usage":{"input_tokens":10,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"raw hello"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"shell","input":{}}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls\"}"}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    let anthropic = vec![StreamChunk::Bytes(
        frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect::<String>()
            .into_bytes(),
    )];
    assert_eq!(
        bedrock_stream::request_route_of(&BTreeMap::from([(
            "request_route".to_owned(),
            GuardrailValue::Text("/v1/messages".to_owned()),
        )])),
        Some("/v1/messages".to_owned())
    );
    assert_eq!(
        bedrock_stream::request_route_of(&BTreeMap::from([(
            "litellm_metadata".to_owned(),
            GuardrailValue::Object(BTreeMap::from([(
                "user_api_key_request_route".to_owned(),
                GuardrailValue::Text("/v1/chat/completions".to_owned()),
            )])),
        )])),
        Some("/v1/chat/completions".to_owned())
    );
    assert_eq!(bedrock_stream::request_route_of(&BTreeMap::new()), None);
    let chat_items = chat_chunks
        .iter()
        .cloned()
        .map(bedrock_convert::chunk_item)
        .collect::<Vec<_>>();
    let anthropic_items = anthropic
        .iter()
        .cloned()
        .map(bedrock_convert::chunk_item)
        .collect::<Vec<_>>();
    assert!(!is_raw_sse_stream(&chat_items));
    assert!(is_raw_sse_stream(&anthropic_items));
    let assembled = bedrock_assembly::assemble(&anthropic, true, 1_700_000_000)
        .await
        .unwrap();
    assert_eq!(
        bedrock_assembly::model_response_text_of(&assembled),
        "raw hello"
    );
    let GuardrailValue::Object(view) = &assembled else {
        panic!("an assembled stream is a JSON object");
    };
    assert_eq!(
        view.get("id"),
        Some(&GuardrailValue::Text("msg-1".to_owned()))
    );
    assert_eq!(
        view.get("model"),
        Some(&GuardrailValue::Text("claude".to_owned()))
    );
    assert!(matches!(
        view.get("choices"),
        Some(GuardrailValue::Array(choices))
            if matches!(choices.first(), Some(GuardrailValue::Object(choice))
                if choice.get("finish_reason") == Some(&GuardrailValue::Text("tool_calls".to_owned()))
                    && matches!(choice.get("message"), Some(GuardrailValue::Object(message))
                        if matches!(message.get("tool_calls"), Some(GuardrailValue::Array(calls))
                            if matches!(calls.first(), Some(GuardrailValue::Object(call))
                                if matches!(call.get("function"), Some(GuardrailValue::Object(function))
                                    if function.get("name") == Some(&GuardrailValue::Text("shell".to_owned()))))))
    )));
    assert!(matches!(
        view.get("usage"),
        Some(GuardrailValue::Object(usage)) if usage.contains_key("completion_tokens")
    ));
    let frames = bedrock_assembly::error_frames("blocked after headers");
    assert!(
        matches!(frames.first(), Some(StreamChunk::Bytes(bytes)) if String::from_utf8_lossy(bytes).contains("blocked after headers"))
    );
}

struct FixedInvocationClock;

impl InvocationClock for FixedInvocationClock {
    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_700_000_000)
    }
}

#[test]
fn builtin_bedrock_block_helpers_preserve_block_message_usage_and_time() {
    let chat = BlockedChat {
        message: "blocked chat".to_owned(),
        model: Some("gpt-4o".to_owned()),
        usage: Some(GuardrailValue::Object(BTreeMap::from([(
            "completion_tokens".to_owned(),
            GuardrailValue::SignedInteger(3),
        )]))),
    };
    let chunks = bedrock_blocks::block_chat_chunks(&chat, &FixedInvocationClock).unwrap();
    let Some(StreamChunk::Json(GuardrailValue::Object(chunk))) = chunks.first() else {
        panic!("a blocked chat produces a JSON stream chunk");
    };
    assert_eq!(
        chunk.get("created"),
        Some(&GuardrailValue::SignedInteger(1_700_000_000))
    );
    assert_eq!(chunk.get("usage"), chat.usage.as_ref());
    assert!(matches!(
        chunk.get("choices"),
        Some(GuardrailValue::Array(choices))
            if matches!(choices.first(), Some(GuardrailValue::Object(choice))
                if choice.get("finish_reason") == Some(&GuardrailValue::Text("content_filter".to_owned())))
    ));
    assert!(matches!(
        chunk.get("choices"),
        Some(GuardrailValue::Array(choices))
            if matches!(choices.first(), Some(GuardrailValue::Object(choice))
                if matches!(choice.get("delta"), Some(GuardrailValue::Object(delta))
                    if delta.get("content") == Some(&GuardrailValue::Text("blocked chat".to_owned()))))
    ));
    let original = GuardrailValue::Object(BTreeMap::from([(
        "id".to_owned(),
        GuardrailValue::Text("msg-original".to_owned()),
    )]));
    let blocked = BlockedMessage {
        message: "blocked message".to_owned(),
        model: "claude".to_owned(),
        original_response: original,
    };
    let frames = bedrock_blocks::block_sse_chunks(&blocked).unwrap();
    assert!(
        frames
            .iter()
            .any(|frame| { String::from_utf8_lossy(frame).contains("blocked message") })
    );
    let joined: String = frames
        .iter()
        .map(|frame| String::from_utf8_lossy(frame).into_owned())
        .collect();
    assert!(joined.contains("\"msg_"));
    assert!(!joined.contains("msg-original"));
    let again = bedrock_blocks::block_sse_chunks(&blocked).unwrap();
    assert_ne!(frames, again);
}

#[test]
fn builtin_bedrock_runtime_adapter_stamps_unique_response_ids() {
    use crate::guardrails::unified_chat::stamps::StampSource as _;

    let adapters = bedrock_stream::RuntimeAdapters {
        clock: Arc::new(FixedInvocationClock),
    };
    let first = adapters.stamp();
    let second = adapters.stamp();
    assert!(first.response_id.starts_with("chatcmpl-"));
    assert!(first.message_id.starts_with("msg_"));
    assert_eq!(first.created_at, 1_700_000_000);
    assert_ne!(first.response_id, second.response_id);
}

async fn stream_through(extra: &str) -> (Result<bool, GuardrailFailure>, Vec<StreamItem>, usize) {
    let server = fixture_server(BEDROCK_BLOCK_RESPONSE).await;
    let guardrail = live(
        "bedrock-stream",
        &format!(
            r#"{{"guardrail":"bedrock","mode":"post_call","default_on":true,{extra}"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY","aws_region_name":"us-west-2","aws_bedrock_runtime_endpoint":"{}"}}"#,
            server.base
        ),
    )
    .await;
    let LiveGuardrail::Vendor(hook) = guardrail.as_ref() else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    let (input, input_rx) = mpsc::channel(4);
    let (output_tx, mut output) = mpsc::channel(4);
    input
        .send(StreamItem::Json(serde_json::from_str(
            r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"flagged content"}}]}"#,
        ).unwrap()))
        .await
        .unwrap();
    input
        .send(StreamItem::Json(
            serde_json::from_str(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#)
                .unwrap(),
        ))
        .await
        .unwrap();
    drop(input);
    let key = BTreeMap::new();
    let mut data = BTreeMap::new();
    let stream = super::super::stream::VendorStream {
        key: &key,
        data: &mut data,
        input: input_rx,
        output: output_tx,
    };
    let handed = match hook.streaming_iterator(stream).await {
        Ok(None) => Ok(true),
        Ok(Some(_remaining)) => Ok(false),
        Err(error) => Err(error),
    };
    let mut emitted = Vec::new();
    while let Some(chunk) = output.recv().await {
        emitted.push(chunk);
    }
    (handed, emitted, server.requests())
}

#[tokio::test]
async fn builtin_bedrock_refuses_a_flagged_buffered_stream() {
    let (handed, emitted, requests) = stream_through("").await;
    assert!(handed.expect("the buffered stream is replaced with the block reply"));
    assert_eq!(requests, 1);
    assert_eq!(emitted.len(), 1);
    let Some(StreamItem::Json(GuardrailValue::Object(chunk))) = emitted.first() else {
        panic!("the buffered stream is replaced with a chat chunk");
    };
    let Some(GuardrailValue::Array(choices)) = chunk.get("choices") else {
        panic!("the replacement stream chunk has choices");
    };
    let Some(GuardrailValue::Object(choice)) = choices.first() else {
        panic!("the replacement stream chunk has a choice");
    };
    let Some(GuardrailValue::Object(message)) = choice.get("message") else {
        panic!("the replacement stream chunk has a message");
    };
    assert_eq!(
        message.get("content"),
        Some(&GuardrailValue::Text("blocked text".to_owned()))
    );
}

#[tokio::test]
async fn builtin_bedrock_scans_an_incremental_stream_through_the_unified_hook() {
    let (handed, emitted, requests) =
        stream_through(r#""streaming_buffer_until_moderated":false,"#).await;
    assert!(requests >= 1);
    assert!(handed.is_err() || !emitted.is_empty());
}

#[tokio::test]
async fn builtin_lakera_builds_with_its_two_hooks() {
    let guardrail = live("lakera", r#"{"guardrail":"lakera","mode":"pre_call"}"#).await;
    assert_vendor(
        &guardrail,
        "lakeraAI_Moderation",
        true,
        true,
        false,
        false,
        false,
    );
}

#[tokio::test]
async fn builtin_lakera_v2_builds_with_its_three_hooks() {
    let guardrail = live(
        "lakera-v2",
        r#"{"guardrail":"lakera_v2","mode":"pre_call","api_key":"test-key"}"#,
    )
    .await;
    assert_vendor(
        &guardrail,
        "LakeraAIGuardrail",
        true,
        true,
        true,
        false,
        false,
    );
}

struct LakeraServer {
    base: String,
    task: JoinHandle<()>,
    requests: Arc<AtomicUsize>,
    authorizations: Arc<Mutex<Vec<String>>>,
}

impl LakeraServer {
    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn authorizations(&self) -> Vec<String> {
        self.authorizations.lock().unwrap().clone()
    }
}

impl Drop for LakeraServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

const BEDROCK_BLOCK_RESPONSE: &str = r#"{"action":"GUARDRAIL_INTERVENED","outputs":[{"text":"blocked text"}],"assessments":[{"topicPolicy":{"topics":[{"name":"denied","type":"DENY","action":"BLOCKED"}]}}],"usage":{"textUnits":7}}"#;

async fn fixture_server(response: &'static str) -> LakeraServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&requests);
    let authorizations = Arc::new(Mutex::new(Vec::new()));
    let signed = Arc::clone(&authorizations);
    let router = Router::new().fallback(move |headers: HeaderMap| {
        seen.fetch_add(1, Ordering::SeqCst);
        let authorization = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        signed.lock().unwrap().push(authorization);
        async move { (StatusCode::OK, response) }
    });
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    LakeraServer {
        base: format!("http://{address}"),
        task,
        requests,
        authorizations,
    }
}

fn lakera_data() -> Object {
    let mut message = BTreeMap::new();
    message.insert("role".to_owned(), GuardrailValue::Text("user".to_owned()));
    message.insert(
        "content".to_owned(),
        GuardrailValue::Text("malicious prompt".to_owned()),
    );
    BTreeMap::from([(
        "messages".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Object(message)]),
    )])
}

#[tokio::test]
async fn builtin_lakera_blocks_only_the_moderation_hook_selected_by_its_default() {
    let server = fixture_server(r#"{"results":[{"flagged":true}]}"#).await;
    let guardrail = live(
        "lakera-http",
        &format!(
            r#"{{"guardrail":"lakera","mode":["pre_call","during_call"],"api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    assert!(matches!(
        guardrail.pre_call(&caller, &mut data, "completion").await,
        Ok(PreCallOutcome::Unchanged)
    ));
    let failure = guardrail
        .moderation(None, &mut data, "completion")
        .await
        .expect_err("the selected moderation hook rejects a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_lakera_v2_blocks_a_flagged_prompt_in_pre_call() {
    let server = fixture_server(
        r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"prompt_attack/jailbreak"}],"payload":[]}"#,
    )
    .await;
    let guardrail = live(
        "lakera-v2-http",
        &format!(
            r#"{{"guardrail":"lakera_v2","mode":"pre_call","api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    let failure = guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect_err("the v2 pre-call hook rejects a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_lakera_v2_blocks_a_flagged_prompt_in_moderation() {
    let server = fixture_server(
        r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"prompt_attack/jailbreak"}],"payload":[]}"#,
    )
    .await;
    let guardrail = live(
        "lakera-v2-moderation",
        &format!(
            r#"{{"guardrail":"lakera_v2","mode":"during_call","api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let mut data = lakera_data();
    let failure = guardrail
        .moderation(None, &mut data, "completion")
        .await
        .expect_err("the v2 moderation hook rejects a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_lakera_v2_passes_a_clean_prompt() {
    let server = fixture_server(r#"{"flagged":false,"breakdown":[],"payload":[]}"#).await;
    let guardrail = live(
        "lakera-v2-clean",
        &format!(
            r#"{{"guardrail":"lakera_v2","mode":"pre_call","api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut data = lakera_data();
    guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect("a clean Lakera v2 answer passes");
}

#[tokio::test]
async fn builtin_lakera_v2_masks_pii_from_a_flagged_prompt() {
    let server = fixture_server(
        r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"pii/email"}],"payload":[{"message_id":0,"start":6,"end":19,"detector_type":"pii/email"}]}"#,
    )
    .await;
    let guardrail = live(
        "lakera-v2-mask",
        &format!(
            r#"{{"guardrail":"lakera_v2","mode":"pre_call","api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut message = BTreeMap::new();
    message.insert("role".to_owned(), GuardrailValue::Text("user".to_owned()));
    message.insert(
        "content".to_owned(),
        GuardrailValue::Text("email a@example.com".to_owned()),
    );
    let mut data = BTreeMap::from([(
        "messages".to_owned(),
        GuardrailValue::Array(vec![GuardrailValue::Object(message)]),
    )]);
    guardrail
        .pre_call(&caller, &mut data, "completion")
        .await
        .expect("PII-only responses are masked");
    let GuardrailValue::Array(messages) = data.get("messages").unwrap() else {
        panic!("the request messages remain an array");
    };
    let GuardrailValue::Object(message) = messages.first().unwrap() else {
        panic!("the request message remains an object");
    };
    assert_eq!(
        message.get("content"),
        Some(&GuardrailValue::Text("email [MASKED EMAIL]".to_owned()))
    );
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        panic!("the Lakera v2 scan records its applied guardrail");
    };
    assert_eq!(
        metadata.get("applied_guardrails"),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "guard-lakera-v2-mask".to_owned(),
        )]))
    );
}

#[tokio::test]
async fn builtin_lakera_v2_masks_pii_from_a_successful_response() {
    let server = fixture_server(
        r#"{"flagged":true,"breakdown":[{"detected":true,"detector_type":"pii/email"}],"payload":[{"message_id":1,"start":6,"end":19,"detector_type":"pii/email"}]}"#,
    )
    .await;
    let guardrail = live(
        "lakera-v2-post-call-mask",
        &format!(
            r#"{{"guardrail":"lakera_v2","mode":"post_call","api_base":"{}","api_key":"test-key"}}"#,
            server.base
        ),
    )
    .await;
    let mut data = lakera_data();
    let mut response: GuardrailValue = serde_json::from_str(
        r#"{"choices":[{"message":{"role":"assistant","content":"email a@example.com"}}]}"#,
    )
    .unwrap();
    let updated = guardrail
        .post_call_success(None, &mut data, Some(&mut response))
        .await
        .expect("the v2 post-call hook masks PII");
    assert_eq!(updated.as_ref(), Some(&response));
    assert!(matches!(
        &response,
        GuardrailValue::Object(fields)
            if matches!(fields.get("choices"), Some(GuardrailValue::Array(choices))
                if matches!(choices.first(), Some(GuardrailValue::Object(choice))
                    if matches!(choice.get("message"), Some(GuardrailValue::Object(message))
                        if message.get("content") == Some(&GuardrailValue::Text("email [MASKED EMAIL]".to_owned())))))
    ));
}

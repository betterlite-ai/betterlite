use super::super::bedrock::aws_optional_params;
use super::super::bedrock_stream::RouteView;
use super::super::scan_cache::{SCAN_CACHE_TTL_SECONDS, UsageScanCache};
use super::{
    BEDROCK_BLOCK_RESPONSE, applied_guardrails, assert_vendor, bedrock_guardrail, bedrock_json,
    choice_content, first_message_content, fixture_server, live, prompt_request,
};
use crate::guardrail_dispatch::classes::GuardrailClasses;
use crate::guardrail_dispatch::live::LiveGuardrail;
use crate::guardrail_dispatch::tests::{caller, install, runtime, test_ports::ports};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_translation::BedrockGuardrailConfigModel;
use betterlite_core::routes::CallType;
use betterlite_core::routes::catalog::{RouteCatalog, RouteEntry};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::builtin_error::BuiltinBuildError;
use betterlite_guardrails::guardrail_scan_cache::ScanCacheStore as _;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::CatalogSnapshot;
use betterlite_prompts::response_tool_calls::structured::RouteCallTypes as _;
use rust_decimal::Decimal;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn builtin_bedrock_builds_with_its_five_hooks() {
    let guardrail = live(
        "bedrock",
        r#"{"guardrail":"bedrock","mode":"pre_call","guardrailIdentifier":"identifier","guardrailVersion":"1"}"#,
    )
    .await;
    let expected = HookOverrides {
        apply_guardrail: true,
        request: RequestHooks {
            pre_call: true,
            moderation: true,
        },
        post_call: PostCallHooks {
            success: true,
            failure: false,
        },
        filter_listed_models: false,
        headers: HeaderHooks {
            response_headers: false,
            accepts_call_info: false,
        },
        streaming: StreamingHooks {
            chunk: false,
            iterator: true,
        },
    };
    assert_vendor(&guardrail, "BedrockGuardrail", expected);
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
    let (guardrail, _server) = bedrock_guardrail(
        "bedrock-http",
        "pre_call",
        r#""default_on":true,"#,
        BEDROCK_BLOCK_RESPONSE,
    )
    .await;
    let mut data = prompt_request("malicious prompt");
    let failure = guardrail
        .pre_call(&caller(), &mut data, "completion")
        .await
        .expect_err("Bedrock blocks a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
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
    let params = r#"{"guardrail":"bedrock","mode":"pre_call","default_on":true,"guardrailIdentifier":"identifier","guardrailVersion":"1","aws_access_key_id":"AKIAIOSFODNN7EXAMPLE","aws_secret_access_key":"wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"}"#;
    install(&held, "bedrock-env", params).await;
    let guardrail = GuardrailClasses::new(held, store)
        .live("bedrock-env")
        .await
        .unwrap();
    let mut data = prompt_request("malicious prompt");
    let failure = guardrail
        .pre_call(&caller(), &mut data, "completion")
        .await
        .expect_err("Bedrock blocks a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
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
    let (guardrail, server) =
        bedrock_guardrail("bedrock-disabled", "pre_call", "", BEDROCK_BLOCK_RESPONSE).await;
    let mut data = prompt_request("malicious prompt");
    let outcome = guardrail.pre_call(&caller(), &mut data, "completion").await;
    let Ok(PreCallOutcome::Data(returned)) = outcome else {
        panic!("a guardrail that does not run returns the request as it came");
    };
    assert_eq!(returned, prompt_request("malicious prompt"));
    assert_eq!(server.requests(), 0);
}

#[tokio::test]
async fn builtin_bedrock_blocks_a_flagged_prompt_in_moderation() {
    let (guardrail, _server) = bedrock_guardrail(
        "bedrock-moderation",
        "during_call",
        r#""default_on":true,"#,
        BEDROCK_BLOCK_RESPONSE,
    )
    .await;
    let mut data = prompt_request("malicious prompt");
    let failure = guardrail
        .moderation(None, &mut data, "completion")
        .await
        .expect_err("Bedrock moderation blocks a flagged prompt");
    assert!(matches!(
        failure,
        GuardrailFailure::HttpObject { status: 400, .. }
    ));
}

#[tokio::test]
async fn builtin_bedrock_masks_a_flagged_prompt_through_its_production_runtime() {
    let (guardrail, _server) = bedrock_guardrail(
        "bedrock-mask",
        "pre_call",
        r#""default_on":true,"mask_request_content":true,"#,
        r#"{"action":"NONE","outputs":[{"text":"sanitized prompt"}],"usage":{"textUnits":1}}"#,
    )
    .await;
    let mut data = prompt_request("malicious prompt");
    guardrail
        .pre_call(&caller(), &mut data, "completion")
        .await
        .expect("the passing scan returns the masked request");
    assert_eq!(
        first_message_content(&data),
        Some(&GuardrailValue::Text("sanitized prompt".to_owned()))
    );
    assert_eq!(
        applied_guardrails(&data),
        Some(&GuardrailValue::Array(vec![GuardrailValue::Text(
            "guard-bedrock-mask".to_owned(),
        )]))
    );
}

#[tokio::test]
async fn builtin_bedrock_masks_a_response_through_its_production_runtime() {
    let (guardrail, _server) = bedrock_guardrail(
        "bedrock-response-mask",
        "post_call",
        r#""default_on":true,"mask_response_content":true,"#,
        r#"{"action":"NONE","outputs":[{"text":"sanitized response"}],"usage":{"textUnits":1}}"#,
    )
    .await;
    let mut data = prompt_request("malicious prompt");
    let mut response: GuardrailValue = serde_json::from_str(
        r#"{"id":"response-id","model":"model","choices":[{"message":{"role":"assistant","content":"original response"}}]}"#,
    )
    .unwrap();
    let updated = guardrail
        .post_call_success(None, &mut data, Some(&mut response))
        .await
        .expect("the response scan succeeds");
    assert_eq!(updated.as_ref(), Some(&response));
    assert_eq!(
        choice_content(&response),
        Some(&GuardrailValue::Text("sanitized response".to_owned()))
    );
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
    let (guardrail, server) = bedrock_guardrail(
        "bedrock-cache-hit",
        "pre_call",
        r#""only_scan_new_messages":true,"#,
        r#"{"action":"NONE","usage":{"textUnits":1}}"#,
    )
    .await;
    let LiveGuardrail::Vendor(hook) = guardrail.as_ref() else {
        panic!("the built-in guardrail must be a vendor hook");
    };
    let mut data = BTreeMap::from([(
        "litellm_session_id".to_owned(),
        GuardrailValue::Text("session-1".to_owned()),
    )]);
    let inputs = GuardrailApiInputs {
        texts: Some(vec!["repeat this text".to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    };
    hook.apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    hook.apply_guardrail(inputs, &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(server.requests(), 1);
}

const PRICED_SCAN: &str = r#"{"action":"NONE","outputs":[],"usage":{"topicPolicyUnits":2}}"#;
const SWAPPED_PRICES: &str = r#"{"bedrock/guardrails": {"guardrail_cost_per_unit": {"topicPolicyUnits": 0.5}, "litellm_provider": "bedrock", "mode": "guardrail"}}"#;

fn logged_cost(data: &Object) -> Decimal {
    let logged = serde_json::to_value(data).unwrap();
    let cost = &logged["metadata"]["standard_logging_guardrail_information"][0]["guardrail_cost"];
    cost.to_string().parse().unwrap()
}

// a scan prices its guardrail units over the map the class ports' store holds when that scan runs
#[tokio::test]
async fn bedrock_runtime_follows_a_swapped_cost_map() {
    let server = fixture_server(PRICED_SCAN).await;
    let inputs = ports();
    let store = Arc::clone(&inputs.model_cost);
    let (held, classes) = runtime(inputs);
    let params = bedrock_json("pre_call", r#""default_on":true,"#, &server.base);
    install(&held, "bedrock-priced", &params).await;
    let guardrail = GuardrailClasses::new(held, classes)
        .live("bedrock-priced")
        .await
        .unwrap();
    let mut before = prompt_request("first prompt");
    guardrail
        .pre_call(&caller(), &mut before, "completion")
        .await
        .expect("the first scan passes");
    assert_eq!(logged_cost(&before), Decimal::ZERO);
    let catalog = ModelCatalog::parse(SWAPPED_PRICES.as_bytes(), UnknownFields::Reject).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    let mut after = prompt_request("second prompt");
    guardrail
        .pre_call(&caller(), &mut after, "completion")
        .await
        .expect("the second scan passes");
    assert_eq!(logged_cost(&after), Decimal::ONE);
}

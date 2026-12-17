#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::super::live::LiveGuardrail;
use super::super::tests::test_ports::ports;
use super::super::tests::{install, runtime};
use super::APPLY_ONLY;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::akto_mirroring::DEFAULT_GUARDRAIL_TIMEOUT;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::grayswan::error::{GraySwanFailure, GraySwanGuardrailAPIError};
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::qualifire::wire::{BlockDetail, QualifireResponse};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

async fn held_vendor(params: &str) -> Arc<LiveGuardrail> {
    held_vendor_with_environment(params, &[]).await
}

async fn held_vendor_with_environment(
    params: &str,
    variables: &[(&str, &str)],
) -> Arc<LiveGuardrail> {
    let mut settings = ports();
    settings.environment = Arc::new(
        variables
            .iter()
            .map(|(key, value)| (String::from(*key), String::from(*value)))
            .collect::<BTreeMap<_, _>>(),
    );
    let (held, store) = runtime(settings);
    install(&held, "apply-test", params).await;
    super::super::classes::GuardrailClasses::new(held, store)
        .live("apply-test")
        .await
        .unwrap()
}

async fn assert_held_builder(params: &str, class: &str) {
    let live = held_vendor(params).await;
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("expected a vendor guardrail");
    };
    assert_eq!(hook.class_name(), class);
    assert_eq!(hook.overrides(), APPLY_ONLY);
    assert!(hook.overrides().apply_guardrail);
    let mut request_data = Object::new();
    let _outcome = hook
        .apply_guardrail(
            GuardrailApiInputs {
                texts: Some(vec!["test input".to_owned()]),
                images: None,
                tools: None,
                tool_calls: None,
                structured_messages: None,
                model: None,
                stream_holdback_chars: None,
            },
            &mut request_data,
            GuardrailInputType::Request,
            None,
        )
        .await;
}

#[test]
fn apply_only_overrides_enable_only_apply_guardrail() {
    assert_eq!(
        APPLY_ONLY,
        HookOverrides {
            apply_guardrail: true,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: false,
                moderation: false,
            },
            post_call: PostCallHooks {
                success: false,
                failure: false,
            },
            headers: HeaderHooks {
                response_headers: false,
                accepts_call_info: false,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: false,
            },
        }
    );
}

struct PassThroughContract;

impl GuardrailContract for PassThroughContract {}

#[tokio::test]
async fn apply_contract_live_wraps_the_guard_as_an_apply_only_vendor() {
    let live = super::contract_live(PassThroughContract, "PassThroughClass");
    let LiveGuardrail::Vendor(hook) = &live else {
        panic!("expected a vendor guardrail");
    };
    assert_eq!(hook.class_name(), "PassThroughClass");
    assert_eq!(hook.overrides(), APPLY_ONLY);
    let mut request_data = Object::new();
    let outcome = hook
        .apply_guardrail(
            GuardrailApiInputs {
                texts: Some(vec!["kept input".to_owned()]),
                images: None,
                tools: None,
                tool_calls: None,
                structured_messages: None,
                model: None,
                stream_holdback_chars: None,
            },
            &mut request_data,
            GuardrailInputType::Request,
            None,
        )
        .await;
    assert_eq!(outcome.unwrap().texts, Some(vec!["kept input".to_owned()]));
}

#[tokio::test]
async fn apply_akto_held_guardrail_builds_with_the_akto_class() {
    assert_held_builder(
        r#"{"guardrail":"akto","mode":"pre_call","akto_base_url":"http://127.0.0.1:1","akto_api_key":"test-key"}"#,
        "AktoGuardrail",
    )
    .await;
}

#[tokio::test]
async fn apply_block_code_execution_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"block_code_execution","mode":"pre_call"}"#,
        "BlockCodeExecutionGuardrail",
    )
    .await;
}

#[tokio::test]
async fn apply_crowdstrike_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"crowdstrike_aidr","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
        "CrowdStrikeAIDRHandler",
    )
    .await;
}

#[tokio::test]
async fn apply_deepkeep_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"deepkeep","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","deepkeep_firewall_id":"firewall"}"#,
        "DeepKeepGuardrail",
    )
    .await;
}

#[tokio::test]
async fn apply_generic_api_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"generic_guardrail_api","mode":"pre_call","api_base":"http://127.0.0.1:1"}"#,
        "GenericGuardrailAPI",
    )
    .await;
}

#[tokio::test]
async fn apply_grayswan_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"grayswan","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
        "GraySwanGuardrail",
    )
    .await;
}

#[tokio::test]
async fn apply_hiddenlayer_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"hiddenlayer","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","version":1}"#,
        "HiddenlayerGuardrail",
    )
    .await;
}

#[tokio::test]
async fn apply_hiddenlayer_v2_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"hiddenlayer","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","version":2}"#,
        "HiddenlayerGuardrailV2",
    )
    .await;
}

#[tokio::test]
async fn apply_promptguard_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"promptguard","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
        "PromptGuardGuardrail",
    )
    .await;
}

#[tokio::test]
async fn apply_qostodian_nexus_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"qostodian_nexus","mode":"pre_call"}"#,
        "QostodianNexus",
    )
    .await;
}

#[tokio::test]
async fn apply_qualifire_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"qualifire","mode":"pre_call"}"#,
        "QualifireGuardrail",
    )
    .await;
}

#[tokio::test]
async fn apply_singulr_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"singulr","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
        "SingulrGuardrail",
    )
    .await;
}

#[tokio::test]
async fn apply_zscaler_held_guardrail_builds_with_its_class() {
    assert_held_builder(
        r#"{"guardrail":"zscaler_ai_guard","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
        "ZscalerAIGuard",
    )
    .await;
}

#[tokio::test]
async fn apply_akto_uses_environment_fallbacks_for_held_args() {
    let live = held_vendor_with_environment(
        r#"{"guardrail":"akto","mode":"pre_call"}"#,
        &[
            ("AKTO_GUARDRAIL_API_BASE", "http://127.0.0.1:1"),
            ("AKTO_API_KEY", "environment-key"),
        ],
    )
    .await;
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("expected a vendor guardrail");
    };
    assert_eq!(hook.class_name(), "AktoGuardrail");
}

#[test]
fn apply_akto_timeout_uses_the_default_for_nonpositive_values() {
    let default = DEFAULT_GUARDRAIL_TIMEOUT;
    assert_eq!(
        super::akto::guardrail_timeout(Some(1)),
        Duration::from_secs(1)
    );
    assert_eq!(super::akto::guardrail_timeout(Some(0)), default);
    assert_eq!(super::akto::guardrail_timeout(Some(-1)), default);
    assert_eq!(super::akto::guardrail_timeout(None), default);
}

#[tokio::test]
async fn apply_deepkeep_uses_environment_fallbacks_for_held_args() {
    let live = held_vendor_with_environment(
        r#"{"guardrail":"deepkeep","mode":"pre_call"}"#,
        &[
            ("DEEPKEEP_API_BASE", "http://127.0.0.1:1"),
            ("DEEPKEEP_API_KEY", "environment-key"),
            ("DEEPKEEP_FIREWALL_ID", "environment-firewall"),
        ],
    )
    .await;
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("expected a vendor guardrail");
    };
    assert_eq!(hook.class_name(), "DeepKeepGuardrail");
}

async fn generic_response(
    State((response, calls)): State<(&'static str, Arc<Mutex<Vec<HeaderMap>>>)>,
    headers: HeaderMap,
) -> &'static str {
    calls.lock().unwrap().push(headers);
    response
}

type ApplyOutcome = Result<GuardrailApiInputs, GuardrailFailure>;

async fn generic_apply(
    response: &'static str,
) -> (
    ApplyOutcome,
    Arc<Mutex<Vec<HeaderMap>>>,
    JoinSet<io::Result<()>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/beta/litellm_basic_guardrail_api", post(generic_response))
        .with_state((response, Arc::clone(&calls)));
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, app).into_future());
    let api_base = format!("http://{address}");
    let params = format!(
        r#"{{"guardrail":"generic_guardrail_api","mode":"pre_call","api_base":"{api_base}","headers":{{"x-static-test":"present"}}}}"#
    );
    let live = held_vendor(&params).await;
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("expected a vendor guardrail");
    };
    let mut request_data = Object::new();
    let outcome = hook
        .apply_guardrail(
            GuardrailApiInputs {
                texts: Some(vec!["test input".to_owned()]),
                images: None,
                tools: None,
                tool_calls: None,
                structured_messages: None,
                model: None,
                stream_holdback_chars: None,
            },
            &mut request_data,
            GuardrailInputType::Request,
            None,
        )
        .await;
    (outcome, calls, server)
}

#[tokio::test]
async fn apply_generic_api_forwards_an_allowed_verdict_and_static_headers() {
    let (outcome, calls, mut server) =
        generic_apply(r#"{"action":"NONE","texts":["test input"]}"#).await;
    assert_eq!(outcome.unwrap().texts, Some(vec!["test input".to_owned()]));
    assert_eq!(calls.lock().unwrap()[0]["x-static-test"], "present");
    server.abort_all();
}

#[tokio::test]
async fn apply_generic_api_forwards_a_blocked_verdict() {
    let (outcome, _calls, mut server) =
        generic_apply(r#"{"action":"BLOCKED","blocked_reason":"blocked"}"#).await;
    assert!(matches!(
        outcome,
        Err(GuardrailFailure::GuardrailRaised { .. })
    ));
    server.abort_all();
}

#[test]
fn apply_vendor_constructor_errors_skip_startup() {
    let error = ApplyVendorError::Config(ConfigError::MissingEnvironment {
        variable: "API_KEY".to_owned(),
        path: "guardrails.0.api_key".to_owned(),
    });
    assert!(error.skips_startup());
}

#[test]
fn apply_vendor_encoded_values_round_trip_rows_and_optional_fields() {
    let row = vec!["first".to_owned(), "second".to_owned()];
    let encoded_rows = row
        .iter()
        .map(|value| {
            serde_json::from_slice::<GuardrailValue>(&serde_json::to_vec(value).unwrap()).unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        encoded_rows
            .iter()
            .map(
                |value| serde_json::from_slice::<String>(&serde_json::to_vec(value).unwrap())
                    .unwrap()
            )
            .collect::<Vec<_>>(),
        row
    );
    assert_eq!(
        None::<&String>.map(|value| {
            serde_json::from_slice::<GuardrailValue>(&serde_json::to_vec(value).unwrap()).unwrap()
        }),
        None
    );
    assert_eq!(
        Some(&"header".to_owned()).map(|value| {
            serde_json::from_slice::<GuardrailValue>(&serde_json::to_vec(value).unwrap()).unwrap()
        }),
        Some(GuardrailValue::Text("header".to_owned()))
    );
}

#[test]
fn apply_deepkeep_encoded_rows_preserve_each_value() {
    let input = vec!["first".to_owned(), "second".to_owned()];
    let encoded = input
        .iter()
        .map(|row| serde_json::from_slice(&serde_json::to_vec(row).unwrap()).unwrap())
        .collect::<Vec<GuardrailValue>>();
    let decoded = encoded
        .iter()
        .map(|value| serde_json::from_slice(&serde_json::to_vec(value).unwrap()).unwrap())
        .collect::<Vec<String>>();
    assert_eq!(decoded, input);
}

#[test]
fn apply_grayswan_array_rows_and_optional_flags_keep_their_shapes() {
    let rows = GuardrailValue::Array(vec![GuardrailValue::Text("row".to_owned())]);
    assert_eq!(
        super::grayswan::array_rows(Some(&rows)),
        vec![GuardrailValue::Text("row".to_owned())]
    );
    assert_eq!(super::grayswan::array_rows(None), Vec::new());
    assert_eq!(
        Some(true).map_or(GuardrailValue::Null, GuardrailValue::Boolean),
        GuardrailValue::Boolean(true)
    );
    assert_eq!(
        None.map_or(GuardrailValue::Null, GuardrailValue::Boolean),
        GuardrailValue::Null
    );
}

#[test]
fn apply_grayswan_block_details_keep_detection_fields() {
    let error = GraySwanGuardrailAPIError::from_failure(GraySwanFailure::Blocked {
        reason: "blocked".to_owned(),
        violation_location: "input",
        violation: 0.9_f64,
        violated_rules: vec![GuardrailValue::Text("rule".to_owned())],
        mutation: Some(true),
        ipi: Some(false),
    });
    let GuardrailFailure::HttpObject { status, detail } = super::grayswan::error_failure(&error)
    else {
        panic!("expected a structured blocked failure");
    };
    assert_eq!(status, 400);
    assert_eq!(detail["mutation"], GuardrailValue::Boolean(true));
    assert_eq!(detail["ipi"], GuardrailValue::Boolean(false));
}

#[test]
fn apply_qualifire_block_details_keep_the_response_values() {
    let detail = super::qualifire::blocked_detail(BlockDetail {
        error: "blocked".to_owned(),
        qualifire_response: QualifireResponse {
            score: GuardrailValue::Decimal(0.9_f64),
            status: GuardrailValue::Text("flagged".to_owned()),
        },
    });
    assert_eq!(detail["error"], GuardrailValue::Text("blocked".to_owned()));
    let GuardrailValue::Object(response) = &detail["qualifire_response"] else {
        panic!("expected Qualifire response fields");
    };
    assert_eq!(
        response["status"],
        GuardrailValue::Text("flagged".to_owned())
    );
}

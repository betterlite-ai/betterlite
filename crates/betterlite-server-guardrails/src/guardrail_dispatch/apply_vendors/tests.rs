use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::super::live::LiveGuardrail;
use super::super::tests::{install, ports, runtime};
use super::super::vendor_hook::VendorHook as _;
use super::APPLY_ONLY;
use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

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

macro_rules! held_builder_test {
    ($name:ident, $params:literal, $class:literal) => {
        #[tokio::test]
        async fn $name() {
            let live = held_vendor($params).await;
            let LiveGuardrail::Vendor(hook) = live.as_ref() else {
                panic!("expected a vendor guardrail");
            };
            assert_eq!(hook.class_name(), $class);
            assert_eq!(hook.overrides(), APPLY_ONLY);
            assert!(hook.overrides().apply_guardrail);
            let mut request_data = Object::new();
            let _outcome = hook
                .apply_guardrail(
                    GuardrailApiInputs {
                        texts: Some(vec!["test input".to_owned()]),
                        ..GuardrailApiInputs::default()
                    },
                    &mut request_data,
                    GuardrailInputType::Request,
                    None,
                )
                .await;
        }
    };
}

#[test]
fn apply_only_overrides_enable_only_apply_guardrail() {
    assert!(APPLY_ONLY.apply_guardrail);
    assert!(!APPLY_ONLY.filter_listed_models);
    assert!(!APPLY_ONLY.request.pre_call);
    assert!(!APPLY_ONLY.request.moderation);
    assert!(!APPLY_ONLY.post_call.success);
    assert!(!APPLY_ONLY.post_call.failure);
    assert!(!APPLY_ONLY.headers.response_headers);
    assert!(!APPLY_ONLY.headers.accepts_call_info);
    assert!(!APPLY_ONLY.streaming.chunk);
    assert!(!APPLY_ONLY.streaming.iterator);
}

held_builder_test!(
    apply_akto_held_guardrail_builds_with_the_akto_class,
    r#"{"guardrail":"akto","mode":"pre_call","akto_base_url":"http://127.0.0.1:1","akto_api_key":"test-key"}"#,
    "AktoGuardrail"
);
held_builder_test!(
    apply_block_code_execution_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"block_code_execution","mode":"pre_call"}"#,
    "BlockCodeExecutionGuardrail"
);
held_builder_test!(
    apply_crowdstrike_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"crowdstrike_aidr","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "CrowdStrikeAIDRHandler"
);
held_builder_test!(
    apply_deepkeep_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"deepkeep","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","deepkeep_firewall_id":"firewall"}"#,
    "DeepKeepGuardrail"
);
held_builder_test!(
    apply_generic_api_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"generic_guardrail_api","mode":"pre_call","api_base":"http://127.0.0.1:1"}"#,
    "GenericGuardrailAPI"
);
held_builder_test!(
    apply_grayswan_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"grayswan","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "GraySwanGuardrail"
);
held_builder_test!(
    apply_hiddenlayer_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"hiddenlayer","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","version":1}"#,
    "HiddenlayerGuardrail"
);
held_builder_test!(
    apply_hiddenlayer_v2_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"hiddenlayer","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","version":2}"#,
    "HiddenlayerGuardrailV2"
);
held_builder_test!(
    apply_promptguard_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"promptguard","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "PromptGuardGuardrail"
);
held_builder_test!(
    apply_qostodian_nexus_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"qostodian_nexus","mode":"pre_call"}"#,
    "QostodianNexus"
);
held_builder_test!(
    apply_qualifire_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"qualifire","mode":"pre_call"}"#,
    "QualifireGuardrail"
);
held_builder_test!(
    apply_singulr_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"singulr","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "SingulrGuardrail"
);
held_builder_test!(
    apply_zscaler_held_guardrail_builds_with_its_class,
    r#"{"guardrail":"zscaler_ai_guard","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "ZscalerAIGuard"
);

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

async fn generic_fixture(
    response: &'static str,
) -> (String, Arc<Mutex<Vec<HeaderMap>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/beta/litellm_basic_guardrail_api", post(generic_response))
        .with_state((response, Arc::clone(&calls)));
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{address}"), calls, server)
}

type ApplyOutcome =
    Result<GuardrailApiInputs, betterlite_guardrails::guardrail_base::failure::GuardrailFailure>;

async fn generic_apply(
    response: &'static str,
) -> (ApplyOutcome, Arc<Mutex<Vec<HeaderMap>>>, JoinHandle<()>) {
    let (api_base, calls, server) = generic_fixture(response).await;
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
                ..GuardrailApiInputs::default()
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
    let (outcome, calls, server) =
        generic_apply(r#"{"action":"NONE","texts":["test input"]}"#).await;
    assert_eq!(outcome.unwrap().texts, Some(vec!["test input".to_owned()]));
    assert_eq!(calls.lock().unwrap()[0]["x-static-test"], "present");
    server.abort();
}

#[tokio::test]
async fn apply_generic_api_forwards_a_blocked_verdict() {
    let (outcome, _calls, server) =
        generic_apply(r#"{"action":"BLOCKED","blocked_reason":"blocked"}"#).await;
    assert!(matches!(
        outcome,
        Err(
            betterlite_guardrails::guardrail_base::failure::GuardrailFailure::GuardrailRaised { .. }
        )
    ));
    server.abort();
}

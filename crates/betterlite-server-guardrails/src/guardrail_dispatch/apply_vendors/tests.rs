#![cfg(test)]

mod fixture;
mod vendors;

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use super::super::live::LiveGuardrail;
use super::super::tests::test_ports::ports;
use super::super::tests::{install, row, runtime};
use super::APPLY_ONLY;
use super::deepkeep::request_timeout;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::akto_mirroring::DEFAULT_GUARDRAIL_TIMEOUT;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_guardrails::akto::error::AktoError;
use betterlite_guardrails::block_code_execution::initializer::InitializerError;
use betterlite_guardrails::crowdstrike_aidr::error::CrowdStrikeError;
use betterlite_guardrails::generic_guardrail_api::contract::GenericApiBuildError;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::grayswan::construction::{
    GraySwanGuardrailSetupError, GraySwanMissingSecrets,
};
use betterlite_guardrails::grayswan::error::{GraySwanFailure, GraySwanGuardrailAPIError};
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::apply_vendor_error::ApplyVendorError;
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_guardrails::hiddenlayer::evaluation::error::EvaluationError;
use betterlite_guardrails::hiddenlayer::hiddenlayer_authentication::error::HiddenlayerError;
use betterlite_guardrails::hiddenlayer::hiddenlayer_authentication::token::JwtError;
use betterlite_guardrails::promptguard::error::PromptGuardError;
use betterlite_guardrails::qohash::QostodianNexusError;
use betterlite_guardrails::qualifire::error::QualifireError;
use betterlite_guardrails::qualifire::wire::{BlockDetail, QualifireResponse};
use betterlite_guardrails::singulr::settings::SettingsError;
use betterlite_guardrails::zscaler_ai_guard::error::ZscalerAiGuardError;
use indexmap::IndexMap;
use rstest::rstest;

use fixture::Fixture;

type ApplyOutcome = Result<GuardrailApiInputs, GuardrailFailure>;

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

fn text_inputs() -> GuardrailApiInputs {
    GuardrailApiInputs {
        texts: Some(vec!["test input".to_owned()]),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: None,
        stream_holdback_chars: None,
    }
}

async fn apply_text(live: &LiveGuardrail, request_data: &mut Object) -> ApplyOutcome {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("expected a vendor guardrail");
    };
    hook.apply_guardrail(
        text_inputs(),
        request_data,
        GuardrailInputType::Request,
        None,
    )
    .await
}

async fn assert_held_builder(params: &str, class: &str) {
    let live = held_vendor(params).await;
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("expected a vendor guardrail");
    };
    assert_eq!(hook.class_name(), class);
    assert_eq!(hook.overrides(), APPLY_ONLY);
    assert!(hook.overrides().apply_guardrail);
    let _outcome = apply_text(&live, &mut Object::new()).await;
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
    assert_eq!(
        apply_text(&live, &mut Object::new()).await,
        Ok(text_inputs())
    );
}

#[rstest]
#[case::akto(
    r#"{"guardrail":"akto","mode":"pre_call","akto_base_url":"http://127.0.0.1:1","akto_api_key":"test-key"}"#,
    "AktoGuardrail"
)]
#[case::block_code_execution(
    r#"{"guardrail":"block_code_execution","mode":"pre_call"}"#,
    "BlockCodeExecutionGuardrail"
)]
#[case::crowdstrike(
    r#"{"guardrail":"crowdstrike_aidr","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "CrowdStrikeAIDRHandler"
)]
#[case::deepkeep(
    r#"{"guardrail":"deepkeep","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","deepkeep_firewall_id":"firewall"}"#,
    "DeepKeepGuardrail"
)]
#[case::generic_api(
    r#"{"guardrail":"generic_guardrail_api","mode":"pre_call","api_base":"http://127.0.0.1:1"}"#,
    "GenericGuardrailAPI"
)]
#[case::grayswan(
    r#"{"guardrail":"grayswan","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "GraySwanGuardrail"
)]
#[case::hiddenlayer(
    r#"{"guardrail":"hiddenlayer","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","version":1}"#,
    "HiddenlayerGuardrail"
)]
#[case::hiddenlayer_v2(
    r#"{"guardrail":"hiddenlayer","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key","version":2}"#,
    "HiddenlayerGuardrailV2"
)]
#[case::promptguard(
    r#"{"guardrail":"promptguard","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "PromptGuardGuardrail"
)]
#[case::qostodian_nexus(
    r#"{"guardrail":"qostodian_nexus","mode":"pre_call"}"#,
    "QostodianNexus"
)]
#[case::qualifire(r#"{"guardrail":"qualifire","mode":"pre_call"}"#, "QualifireGuardrail")]
#[case::singulr(
    r#"{"guardrail":"singulr","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "SingulrGuardrail"
)]
#[case::zscaler(
    r#"{"guardrail":"zscaler_ai_guard","mode":"pre_call","api_base":"http://127.0.0.1:1","api_key":"test-key"}"#,
    "ZscalerAIGuard"
)]
#[tokio::test]
async fn apply_held_guardrail_builds_with_its_class(#[case] params: &str, #[case] class: &str) {
    assert_held_builder(params, class).await;
}

#[rstest]
#[case::positive(Some(1), Duration::from_secs(1))]
#[case::zero(Some(0), DEFAULT_GUARDRAIL_TIMEOUT)]
#[case::unset(None, DEFAULT_GUARDRAIL_TIMEOUT)]
fn apply_akto_timeout_uses_the_default_for_zero_and_unset(
    #[case] seconds: Option<i64>,
    #[case] expected: Duration,
) {
    assert_eq!(super::akto::guardrail_timeout(seconds).unwrap(), expected);
}

#[test]
fn apply_akto_negative_timeout_is_an_error_naming_the_field() {
    let error = super::akto::guardrail_timeout(Some(-1)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "guardrails.0.litellm_params.guardrail_timeout must be a nonnegative number of seconds"
    );
    assert!(matches!(error, ApplyVendorError::NegativeTimeout { .. }));
}

#[rstest]
#[case::configured(Some(2.5_f64), Duration::from_millis(2500))]
#[case::zero(Some(0.0_f64), Duration::ZERO)]
#[case::unset(None, Duration::from_secs(600))]
fn apply_deepkeep_timeout_keeps_a_configured_value_and_rejects_a_negative_one(
    #[case] seconds: Option<f64>,
    #[case] expected: Duration,
) {
    assert_eq!(request_timeout(seconds).unwrap(), expected);
}

#[test]
fn apply_deepkeep_negative_timeout_is_an_error_naming_the_field() {
    let error = request_timeout(Some(-1.0_f64)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "guardrails.0.litellm_params.timeout must be a finite nonnegative number of seconds"
    );
    assert!(matches!(error, ApplyVendorError::InvalidTimeout { .. }));
}

#[tokio::test]
async fn apply_deepkeep_missing_secret_fails_startup() {
    let (held, _store) = runtime(ports());
    let error = initialize_guardrail(
        held.handler(),
        row(
            "apply-test",
            r#"{"guardrail":"deepkeep","mode":"pre_call"}"#,
        ),
        GuardrailDefinitionLocation::Config,
    )
    .await
    .unwrap_err();
    let RegistryError::Class(cause) = error else {
        panic!("expected a class build error");
    };
    let ClassBuildError::ApplyVendor(vendor) = *cause else {
        panic!("expected an apply vendor error");
    };
    assert!(matches!(vendor, ApplyVendorError::DeepKeepSecrets(_)));
    assert!(!vendor.skips_startup());
}

async fn generic_apply(reply: &'static str, suffix: &str) -> (ApplyOutcome, Fixture) {
    let fixture = Fixture::serve(reply).await;
    let base = &fixture.base;
    let live = held_vendor(&format!(
        r#"{{"guardrail":"generic_guardrail_api","mode":"pre_call","api_base":"{base}{suffix}","api_key":"test-key","headers":{{"x-static-test":"present"}},"additional_provider_specific_params":{{"region":"static","kept":"yes"}}}}"#
    ))
    .await;
    let mut data: Object = serde_json::from_str(
        r#"{"body":{"guardrails":[{"guard-apply-test":{"extra_body":{"region":"dynamic"}}}]}}"#,
    )
    .unwrap();
    let outcome = apply_text(&live, &mut data).await;
    (outcome, fixture)
}

#[tokio::test]
async fn apply_generic_api_sends_headers_and_merged_provider_params() {
    let (outcome, fixture) = generic_apply(r#"{"action":"NONE","texts":["test input"]}"#, "").await;
    assert_eq!(outcome, Ok(text_inputs()));
    let seen = fixture.first();
    assert_eq!(seen.headers["x-static-test"], "present");
    assert_eq!(seen.headers["x-api-key"], "test-key");
    assert_eq!(seen.headers["content-type"], "application/json");
    assert_eq!(
        seen.field("additional_provider_specific_params"),
        serde_json::from_str::<GuardrailValue>(r#"{"region":"dynamic","kept":"yes"}"#).unwrap()
    );
}

#[rstest]
#[case::reason(r#"{"action":"BLOCKED","blocked_reason":"blocked"}"#, "blocked")]
#[case::no_reason(r#"{"action":"BLOCKED"}"#, "Content violates policy")]
#[tokio::test]
async fn apply_generic_api_raises_a_blocked_verdict(
    #[case] reply: &'static str,
    #[case] message: &str,
) {
    let (outcome, _fixture) = generic_apply(reply, "").await;
    assert_eq!(
        outcome,
        Err(GuardrailFailure::GuardrailRaised {
            guardrail_name: Some("generic_guardrail_api".to_owned()),
            message: message.to_owned(),
            wrap_default_message: false,
            status_code: 400,
            blocked_content: true,
        })
    );
}

#[rstest]
#[case::bare("", "/beta/litellm_basic_guardrail_api")]
#[case::trailing_slash("/", "/beta/litellm_basic_guardrail_api")]
#[case::endpoint(
    "/beta/litellm_basic_guardrail_api",
    "/beta/litellm_basic_guardrail_api"
)]
#[case::endpoint_with_trailing_slash(
    "/beta/litellm_basic_guardrail_api/",
    "/beta/litellm_basic_guardrail_api/beta/litellm_basic_guardrail_api"
)]
#[tokio::test]
async fn apply_generic_api_appends_the_endpoint_like_litellm(
    #[case] suffix: &str,
    #[case] path: &str,
) {
    let (_outcome, fixture) =
        generic_apply(r#"{"action":"NONE","texts":["test input"]}"#, suffix).await;
    assert_eq!(fixture.first().path, path);
}

#[rstest]
#[case::akto(ApplyVendorError::Akto(AktoError::MissingApiKey), true)]
#[case::block_code_execution(
    ApplyVendorError::BlockCodeExecution(InitializerError::MissingGuardrailName),
    true
)]
#[case::config(
    ApplyVendorError::Config(ConfigError::MissingEnvironment {
        variable: "AKTO_API_KEY".to_owned(),
        path: "guardrails.0.litellm_params.akto_api_key".to_owned(),
    }),
    true
)]
#[case::crowdstrike_missing_secret(
    ApplyVendorError::CrowdStrike(CrowdStrikeError::MissingEnvironment {
        name: "CS_AIDR_TOKEN"
    }),
    false
)]
#[case::crowdstrike_invalid_param(
    ApplyVendorError::CrowdStrike(CrowdStrikeError::InvalidParam { name: "timeout" }),
    true
)]
#[case::deepkeep_missing_secret(
    ApplyVendorError::DeepKeepSecrets(ConfigError::MissingEnvironment {
        variable: "DEEPKEEP_API_KEY".to_owned(),
        path: "guardrails.0.litellm_params.api_key".to_owned(),
    }),
    false
)]
#[case::generic_api(
    ApplyVendorError::GenericApi(GenericApiBuildError::MissingApiBase),
    true
)]
#[case::grayswan_missing_secret(
    ApplyVendorError::GraySwan(GraySwanGuardrailSetupError::MissingSecrets(
        GraySwanMissingSecrets
    )),
    false
)]
#[case::grayswan_timeout(
    ApplyVendorError::GraySwan(GraySwanGuardrailSetupError::Timeout {
        seconds: -1.0_f64,
        source: Duration::try_from_secs_f64(-1.0_f64).unwrap_err(),
    }),
    true
)]
#[case::hiddenlayer_missing_api_id(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::MissingApiId)),
    false
)]
#[case::hiddenlayer_missing_api_key(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::MissingApiKey)),
    false
)]
#[case::hiddenlayer_status(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::Status {
        status: 500,
        body: String::new(),
    })),
    true
)]
#[case::hiddenlayer_jwt_transport(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::Jwt(JwtError::Transport {
        source: ports().client.client.get("not a url").build().unwrap_err(),
    }))),
    false
)]
#[case::hiddenlayer_jwt_status(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::Jwt(JwtError::Status {
        status: 401,
        body: String::new(),
    }))),
    false
)]
#[case::hiddenlayer_jwt_invalid_response(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::Jwt(JwtError::InvalidResponse {
        body: "{}".to_owned(),
    }))),
    false
)]
#[case::hiddenlayer_jwt_decode(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::Jwt(JwtError::Decode {
        source: serde_json::from_str::<GuardrailValue>("not json").unwrap_err(),
    }))),
    true
)]
#[case::hiddenlayer_jwt_body(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::Jwt(JwtError::Body {
        source: io::Error::other("closed"),
    }))),
    false
)]
#[case::hiddenlayer_jwt_too_large(
    ApplyVendorError::Hiddenlayer(EvaluationError::Auth(HiddenlayerError::Jwt(JwtError::TooLarge {
        limit: 1,
    }))),
    false
)]
#[case::hiddenlayer_shape(
    ApplyVendorError::Hiddenlayer(EvaluationError::Shape { field: "evaluation" }),
    true
)]
#[case::promptguard_missing_credentials(
    ApplyVendorError::PromptGuard(PromptGuardError::MissingCredentials),
    false
)]
#[case::promptguard_timeout(
    ApplyVendorError::PromptGuard(PromptGuardError::UnrepresentableTimeout {
        source: Duration::try_from_secs_f64(-1.0_f64).unwrap_err(),
    }),
    true
)]
#[case::qostodian_nexus(
    ApplyVendorError::QostodianNexus(QostodianNexusError::UnrepresentableTimeout {
        source: Duration::try_from_secs_f64(-1.0_f64).unwrap_err(),
    }),
    true
)]
#[case::qualifire(
    ApplyVendorError::Qualifire(QualifireError::ResponseTooLarge { limit: 1 }),
    true
)]
#[case::singulr(
    ApplyVendorError::Singulr(SettingsError::PlainHttp {
        api_base: "http://example.test".to_owned(),
    }),
    true
)]
#[case::zscaler(ApplyVendorError::Zscaler(ZscalerAiGuardError::DetectorShape), true)]
#[case::negative_timeout(
    ApplyVendorError::NegativeTimeout {
        path: "guardrails.0.litellm_params.guardrail_timeout".to_owned(),
    },
    true
)]
#[case::invalid_timeout(request_timeout(Some(-1.0_f64)).unwrap_err(), true)]
#[tokio::test]
async fn apply_vendor_constructor_errors_skip_startup_only_for_value_and_type_errors(
    #[case] error: ApplyVendorError,
    #[case] skips: bool,
) {
    assert_eq!(error.skips_startup(), skips);
    assert_eq!(ClassBuildError::ApplyVendor(error).skips_startup(), skips);
}

#[rstest]
#[case::flags(
    Some(true),
    Some(false),
    GuardrailValue::Boolean(true),
    GuardrailValue::Boolean(false)
)]
#[case::no_flags(None, None, GuardrailValue::Null, GuardrailValue::Null)]
fn apply_grayswan_block_details_keep_detection_fields(
    #[case] mutation: Option<bool>,
    #[case] ipi: Option<bool>,
    #[case] mutation_value: GuardrailValue,
    #[case] ipi_value: GuardrailValue,
) {
    let error = GraySwanGuardrailAPIError::from_failure(GraySwanFailure::Blocked {
        reason: "blocked".to_owned(),
        violation_location: "input",
        violation: 0.9_f64,
        violated_rules: vec![GuardrailValue::Text("rule".to_owned())],
        mutation,
        ipi,
    });
    assert_eq!(
        super::grayswan::error_failure(&error),
        GuardrailFailure::HttpObject {
            status: 400,
            detail: IndexMap::from([
                (
                    "error".to_owned(),
                    GuardrailValue::Text("Blocked by Gray Swan Guardrail".to_owned()),
                ),
                (
                    "violation_location".to_owned(),
                    GuardrailValue::Text("input".to_owned()),
                ),
                ("violation".to_owned(), GuardrailValue::Decimal(0.9_f64)),
                (
                    "violated_rules".to_owned(),
                    GuardrailValue::Array(vec![GuardrailValue::Text("rule".to_owned())]),
                ),
                ("mutation".to_owned(), mutation_value),
                ("ipi".to_owned(), ipi_value),
            ]),
        }
    );
}

#[test]
fn apply_qualifire_block_details_keep_the_response_values() {
    let detail = super::qualifire::blocked_detail(BlockDetail {
        error: "Violated guardrail policy".to_owned(),
        qualifire_response: QualifireResponse {
            score: GuardrailValue::Decimal(0.9_f64),
            status: GuardrailValue::Text("flagged".to_owned()),
        },
    });
    assert_eq!(
        detail,
        IndexMap::from([
            (
                "error".to_owned(),
                GuardrailValue::Text("Violated guardrail policy".to_owned()),
            ),
            (
                "qualifire_response".to_owned(),
                GuardrailValue::Object(BTreeMap::from([
                    ("score".to_owned(), GuardrailValue::Decimal(0.9_f64)),
                    (
                        "status".to_owned(),
                        GuardrailValue::Text("flagged".to_owned()),
                    ),
                ])),
            ),
        ])
    );
}

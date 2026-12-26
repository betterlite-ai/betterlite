use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::sections::cisco_verdict_contracts::{
    Configured as CiscoConfigured, FallbackAction as CiscoFallback, FlaggedAction, InspectionType,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::decode::decode_litellm_params;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_records::error::GuardrailRecordError;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
use betterlite_guardrails::guardrail_registry::error::RegistryError;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_guardrails::hook_initializers::purview::initialize_purview;
use betterlite_guardrails::microsoft_purview::purview_dlp_hooks::error::PurviewHookError;
use betterlite_guardrails::panw_prisma_airs::construct::ConstructError as PanwConstructError;
use betterlite_guardrails::purview_dlp_evaluation::error_handling::PurviewDlpHttpError;
use betterlite_guardrails::straiker::delivery::settings::{
    SettingsError as StraikerSettingsError, StraikerSettings,
};
use betterlite_guardrails::third_party_init_a::cisco::initialize_cisco;
use betterlite_guardrails::third_party_init_b::straiker::initialize_straiker;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use super::super::cisco::config::resolve as cisco_resolve;
use super::super::fields::{log_field, object_value, text_value};
use super::super::hooks::{APPLY, MOD, POST, PRE, STREAM, overrides};
use super::super::purview::{hook_failure, identity_of, timeout_duration};
use super::test_ports::key;
use crate::guardrail_dispatch::apply_vendors::APPLY_ONLY;
use crate::guardrail_dispatch::tests::test_ports::ports;
use crate::guardrail_dispatch::tests::{row, runtime};
use crate::guardrails::callback_caps::traits::HookOverrides;

mod panw;

fn params(json: &str) -> LitellmParams {
    decode_litellm_params(json.as_bytes()).unwrap()
}

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn assert_timeout(actual: f64, expected: f64) {
    assert_eq!(actual.to_bits(), expected.to_bits());
}

fn assert_cisco_rules(configured: &CiscoConfigured) {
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
}

async fn inspect_build_error(id: &str, params: &str) -> ClassBuildError {
    let (held, _store) = runtime(ports());
    let result = initialize_guardrail(
        held.handler(),
        row(id, params),
        GuardrailDefinitionLocation::Config,
    )
    .await;
    let Err(RegistryError::Class(error)) = result else {
        panic!("expected inspect vendor class build error");
    };
    *error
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
    assert_timeout(configured.timeout, 12.0_f64);
    assert_cisco_rules(&configured);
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
    assert_timeout(configured.timeout, 60.0_f64);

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
    assert_timeout(inferred_configured.timeout, 10.0_f64);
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
    assert_timeout(configured.timeout, 1.0_f64);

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
    assert_timeout(env_configured.timeout, 10.0_f64);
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
        "completion".parse::<CallType>().ok(),
        Some(CallType::Completion)
    ));
    assert!(matches!(
        "anthropic_messages".parse::<CallType>().ok(),
        Some(CallType::AnthropicMessages)
    ));
    assert_eq!("not_a_call_type".parse::<CallType>().ok(), None);
    assert_eq!("".parse::<CallType>().ok(), None);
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
        &failure,
        GuardrailFailure::HttpObject { status: 403_u16, detail: actual } if actual == &detail
    ));

    let record = hook_failure(PurviewHookError::Record {
        source: Box::new(GuardrailRecordError::MessagesShape {
            call_type: "completion".to_owned(),
        }),
    });
    assert!(matches!(
        &record,
        GuardrailFailure::Other(text)
            if text == "the Purview DLP guardrail record could not be written"
    ));
}

#[test]
fn inspect_hook_overrides_helper() {
    let none = overrides(0_u8);
    assert_eq!(none, HookOverrides::default());
    assert_apply_overrides();
    assert_request_overrides();
    assert_stream_overrides();
    assert_all_overrides();
}

fn assert_apply_overrides() {
    let apply = overrides(APPLY);
    assert!(apply.apply_guardrail);
    assert!(!apply.request.pre_call);
    assert!(!apply.request.moderation);
    assert!(!apply.post_call.success);
    assert!(!apply.streaming.iterator);
}

fn assert_request_overrides() {
    let request = overrides(PRE | MOD);
    assert!(!request.apply_guardrail);
    assert!(request.request.pre_call);
    assert!(request.request.moderation);
    assert!(!request.post_call.success);
    assert!(!request.streaming.iterator);
}

fn assert_stream_overrides() {
    let stream = overrides(POST | STREAM);
    assert!(stream.post_call.success);
    assert!(stream.streaming.iterator);
    assert!(!stream.request.pre_call);
}

fn assert_all_overrides() {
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
    assert_eq!(log_field(&data, None, &["k"]).as_deref(), Some("from-data"));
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
    let cisco_error = inspect_build_error(
        "cisco",
        r#"{"guardrail":"cisco_ai_defense","mode":"pre_call"}"#,
    )
    .await;
    assert!(matches!(
        &cisco_error,
        ClassBuildError::InspectVendor(InspectVendorError::CiscoMissingSecrets)
    ));
    assert!(!cisco_error.skips_startup());

    let panw_error = inspect_build_error(
        "panw",
        r#"{"guardrail":"panw_prisma_airs","mode":"pre_call"}"#,
    )
    .await;
    assert!(matches!(
        &panw_error,
        ClassBuildError::InspectVendor(InspectVendorError::Panw(PanwConstructError::MissingApiKey))
    ));
    assert!(panw_error.skips_startup());
}

#[tokio::test]
async fn inspect_build_errors_reject_invalid_panw_parameter() {
    let panw_invalid_error = inspect_build_error(
        "panw-bad",
        r#"{"guardrail":"panw_prisma_airs","mode":"pre_call","api_key":"k","mask_on_block":"yes"}"#,
    )
    .await;
    assert!(matches!(
        &panw_invalid_error,
        ClassBuildError::InspectVendor(InspectVendorError::InvalidParam("mask_on_block", _))
    ));
    assert!(panw_invalid_error.skips_startup());
}

#[tokio::test]
async fn inspect_build_errors_reject_negative_timeouts() {
    let purview_error = inspect_build_error(
        "purview-timeout",
        r#"{"guardrail":"microsoft_purview","mode":"pre_call","tenant_id":"t","client_id":"c","client_secret":"s","timeout":-1}"#,
    )
    .await;
    assert!(matches!(
        &purview_error,
        ClassBuildError::InspectVendor(InspectVendorError::Timeout("timeout", _))
    ));
    assert!(purview_error.skips_startup());

    let straiker_error = inspect_build_error(
        "straiker-timeout",
        r#"{"guardrail":"straiker","mode":"pre_call","api_key":"sk_live_test","timeout":-1}"#,
    )
    .await;
    assert!(matches!(
        &straiker_error,
        ClassBuildError::InspectVendor(InspectVendorError::StraikerSettings(
            StraikerSettingsError::Timeout { value }
        )) if value.to_bits() == (-1.0_f64).to_bits()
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

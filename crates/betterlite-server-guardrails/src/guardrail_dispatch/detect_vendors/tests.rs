#![cfg(test)]

mod fixtures;
mod guardrails_ai;
mod ibm;
mod lasso;
mod noma;
mod pangea;
mod repello;
mod startup;
mod test_ports;
mod vendor_support;

use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::guardrails_ai_guardrail::InputFormat;
use betterlite_guardrails::hook_initializers::ibm::IbmArgs;
use betterlite_guardrails::pangea::error::PangeaGuardrailError;
use betterlite_guardrails::repello_lifecycle::config::RepelloLifecycleError;
use betterlite_guardrails::third_party_init_a::guardrails_ai::GuardrailsAiArgs;
use betterlite_guardrails::third_party_init_a::lasso::LassoFolderArgs;
use secrecy::SecretString;

use self::test_ports::{base_for, env_ports, live_vendor, one_mode, params, ports};
use self::vendor_support::object;
use super::super::live::LiveGuardrail;
use super::{
    MOD, POST, PRE, STREAM, guardrails_ai as vendor_guardrails_ai, ibm as vendor_ibm,
    lasso as vendor_lasso, noma as vendor_noma, overrides, pangea as vendor_pangea,
    repello as vendor_repello,
};

fn vendor_name(live: &LiveGuardrail) -> &'static str {
    let LiveGuardrail::Vendor(hook) = live else {
        panic!("expected a vendor hook");
    };
    hook.class_name()
}

fn build_ibm() -> IbmArgs {
    IbmArgs {
        guardrail_name: "guard-ibm".to_owned(),
        auth_token: SecretString::from("token"),
        base_url: "http://127.0.0.1:9".to_owned(),
        detector_id: "det-1".to_owned(),
        is_detector_server: true,
        detector_params: BTreeMap::new(),
        extra_headers: BTreeMap::new(),
        score_threshold: None,
        block_on_detection: true,
        verify_ssl: true,
        default_on: true,
        event_hook: one_mode("pre_call"),
        timeout: None,
    }
}

fn build_error(result: Result<LiveGuardrail, ClassBuildError>) -> ClassBuildError {
    let Err(error) = result else {
        panic!("expected the guardrail build to fail");
    };
    error
}

#[tokio::test]
async fn detect_vendor_kinds_report_ibm_lasso_and_noma_overrides() {
    let (ibm, _) = live_vendor(
        "ibm-kind",
        r#"{"guardrail":"ibm_guardrails","mode":["pre_call","during_call","post_call"],"default_on":true,"auth_token":"t","base_url":"http://127.0.0.1:9","detector_id":"d"}"#,
    )
    .await;
    assert_eq!(vendor_name(&ibm), "IBMGuardrailDetector");
    assert_eq!(ibm.overrides(), overrides(PRE | MOD | POST | STREAM));

    let (lasso, _) = live_vendor(
        "lasso-kind",
        r#"{"guardrail":"lasso","mode":["pre_call","during_call","post_call"],"default_on":true,"api_key":"k","api_base":"http://127.0.0.1:9"}"#,
    )
    .await;
    assert_eq!(vendor_name(&lasso), "LassoGuardrail");
    assert_eq!(lasso.overrides(), overrides(PRE | MOD | POST));

    let (noma, _) = live_vendor(
        "noma-kind",
        r#"{"guardrail":"noma","mode":["pre_call","during_call","post_call"],"default_on":true,"api_key":"k","api_base":"http://127.0.0.1:9"}"#,
    )
    .await;
    assert_eq!(vendor_name(&noma), "NomaGuardrail");
    assert_eq!(noma.overrides(), overrides(PRE | MOD | POST | STREAM));
}

#[tokio::test]
async fn detect_vendor_kinds_report_pangea_guardrails_ai_and_repello_overrides() {
    let (pangea, _) = live_vendor(
        "pangea-kind",
        r#"{"guardrail":"pangea","mode":["pre_call","post_call"],"default_on":true,"api_key":"k","api_base":"http://127.0.0.1:9"}"#,
    )
    .await;
    assert_eq!(vendor_name(&pangea), "PangeaHandler");
    assert_eq!(pangea.overrides(), overrides(PRE | POST));

    let (guardrails, _) = live_vendor(
        "guardrails-kind",
        r#"{"guardrail":"guardrails_ai","mode":["pre_call","post_call"],"default_on":true,"guard_name":"my-guard","api_base":"http://127.0.0.1:9"}"#,
    )
    .await;
    assert_eq!(vendor_name(&guardrails), "GuardrailsAI");
    assert_eq!(guardrails.overrides(), overrides(PRE | POST));

    let (repello, _) = live_vendor(
        "repello-kind",
        r#"{"guardrail":"repelloai","mode":["pre_call","post_call"],"default_on":true,"api_key":"k","api_base":"http://127.0.0.1:9","asset_id":"asset-1"}"#,
    )
    .await;
    assert_eq!(vendor_name(&repello), "RepelloAIGuardrail");
    assert_eq!(repello.overrides(), overrides(PRE | POST | STREAM));
}

#[tokio::test]
async fn detect_noma_use_v2_builds_the_v2_class_and_answers_apply_guardrail() {
    let fixture = fixtures::serve_noma(200, r#"{"action":"NONE"}"#).await;
    let config = format!(
        r#"{{"guardrail":"noma","mode":["pre_call"],"default_on":true,"api_key":"noma-key","api_base":"{}","use_v2":true}}"#,
        fixture.base
    );
    let (live, _) = live_vendor("noma-use-v2", &config).await;
    assert_eq!(vendor_name(&live), "NomaV2Guardrail");
    assert!(live.overrides().apply_guardrail);
    let inputs: GuardrailApiInputs = serde_json::from_str(r#"{"texts":["hello"]}"#).unwrap();
    let mut request_data = object("{}");
    let returned = live
        .apply_guardrail(
            inputs.clone(),
            &mut request_data,
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    assert_eq!(returned, inputs);
    assert_eq!(fixture.requests(), 1);
}

#[test]
fn detect_ibm_build_rejects_bad_timeout_headers_and_event_hook() {
    let mut timeout_args = build_ibm();
    timeout_args.timeout = Some(-1.0_f64);
    let base = base_for("guard-ibm", one_mode("pre_call"));
    let timeout_error = build_error(vendor_ibm::build(&ports(), &timeout_args, &base));
    assert!(matches!(
        &timeout_error,
        ClassBuildError::DetectVendor(DetectVendorError::Timeout(..))
    ));
    assert!(timeout_error.skips_startup());

    let mut header_args = build_ibm();
    header_args
        .extra_headers
        .insert("x-bad".to_owned(), GuardrailValue::Boolean(true));
    let header_error = build_error(vendor_ibm::build(&ports(), &header_args, &base));
    assert!(matches!(
        &header_error,
        ClassBuildError::DetectVendor(DetectVendorError::InvalidParam(..))
    ));
    assert!(header_error.to_string().contains("extra_headers"));

    let mut hook_args = build_ibm();
    hook_args.event_hook = one_mode("bogus_hook");
    let hook_error = build_error(vendor_ibm::build(&ports(), &hook_args, &base));
    assert!(matches!(
        &hook_error,
        ClassBuildError::DetectVendor(DetectVendorError::InvalidParam(..))
    ));
    assert!(hook_error.to_string().contains("event_hook"));
}

#[test]
fn detect_lasso_build_requires_api_key() {
    let args = LassoFolderArgs {
        name: "guard-lasso".to_owned(),
        api_key: None,
        api_base: Some("http://127.0.0.1:9".to_owned()),
        user_id: None,
        conversation_id: None,
        event_hook: one_mode("pre_call"),
        default_on: true,
        timeout: None,
    };
    let base = base_for("guard-lasso", one_mode("pre_call"));
    let empty = env_ports(&[("LASSO_API_KEY", "")]);
    let missing_key_error = build_error(vendor_lasso::build(&empty, &args, &base));
    assert!(matches!(
        &missing_key_error,
        ClassBuildError::DetectVendor(DetectVendorError::LassoMissingKey)
    ));
    assert!(!missing_key_error.skips_startup());

    let mut bad = args;
    bad.api_key = Some(SecretString::from("key"));
    bad.timeout = Some(f64::NAN);
    let timeout_error = build_error(vendor_lasso::build(&ports(), &bad, &base));
    assert!(matches!(
        &timeout_error,
        ClassBuildError::DetectVendor(DetectVendorError::Timeout(..))
    ));
}

#[test]
fn detect_guardrails_ai_build_rejects_bad_timeout() {
    let args = GuardrailsAiArgs {
        name: "guard-ai".to_owned(),
        api_base: Some("http://127.0.0.1:9".to_owned()),
        api_key: None,
        event_hook: one_mode("pre_call"),
        default_on: true,
        guard_name: "my-guard".to_owned(),
        guardrails_ai_api_input_format: InputFormat::LlmOutput,
        timeout: Some(-2.0_f64),
    };
    let error = build_error(vendor_guardrails_ai::build(
        &ports(),
        &args,
        &base_for("guard-ai", one_mode("pre_call")),
    ));
    assert!(matches!(
        &error,
        ClassBuildError::DetectVendor(DetectVendorError::Timeout(..))
    ));
    assert!(error.skips_startup());
}

#[tokio::test]
async fn detect_repello_build_errors_mark_the_right_startup_behavior() {
    let base = base_for("guard-repello", one_mode("pre_call"));
    let missing_key = params(
        r#"{"guardrail":"repelloai","mode":"pre_call","api_base":"http://127.0.0.1:9","asset_id":"asset-1"}"#,
    );
    let missing_key_error = build_error(vendor_repello::build(&ports(), &missing_key, &base).await);
    assert!(matches!(
        &missing_key_error,
        ClassBuildError::DetectVendor(DetectVendorError::Repello(
            RepelloLifecycleError::MissingApiKey
        ))
    ));
    assert!(!missing_key_error.skips_startup());

    let missing_asset = params(
        r#"{"guardrail":"repelloai","mode":"pre_call","api_key":"k","api_base":"http://127.0.0.1:9"}"#,
    );
    let missing_asset_error =
        build_error(vendor_repello::build(&ports(), &missing_asset, &base).await);
    assert!(matches!(
        &missing_asset_error,
        ClassBuildError::DetectVendor(DetectVendorError::Repello(
            RepelloLifecycleError::MissingAssetId
        ))
    ));
    assert!(missing_asset_error.skips_startup());

    let bad_hook = params(
        r#"{"guardrail":"repelloai","mode":"bogus","api_key":"k","api_base":"http://127.0.0.1:9","asset_id":"asset-1"}"#,
    );
    let bad_hook_error = build_error(vendor_repello::build(&ports(), &bad_hook, &base).await);
    assert!(matches!(
        &bad_hook_error,
        ClassBuildError::DetectVendor(DetectVendorError::Repello(
            RepelloLifecycleError::InvalidEventHook { .. }
        ))
    ));
}

#[test]
fn detect_pangea_build_requires_api_key() {
    let missing =
        params(r#"{"guardrail":"pangea","mode":"pre_call","api_base":"http://127.0.0.1:9"}"#);
    let error = build_error(vendor_pangea::build(
        &ports(),
        &missing,
        &base_for("guard-pangea", one_mode("pre_call")),
    ));
    assert!(matches!(
        &error,
        ClassBuildError::DetectVendor(DetectVendorError::Pangea(
            PangeaGuardrailError::MissingSecrets
        ))
    ));
    assert!(!error.skips_startup());
}

#[test]
fn detect_noma_build_rejects_bad_timeout() {
    let bad = params(
        r#"{"guardrail":"noma","mode":"pre_call","api_key":"k","api_base":"http://127.0.0.1:9","timeout":-1}"#,
    );
    let error = build_error(vendor_noma::build(
        &ports(),
        &bad,
        &base_for("guard-noma", one_mode("pre_call")),
    ));
    assert!(matches!(
        &error,
        ClassBuildError::DetectVendor(DetectVendorError::Noma(_))
    ));
    assert!(error.skips_startup());
}

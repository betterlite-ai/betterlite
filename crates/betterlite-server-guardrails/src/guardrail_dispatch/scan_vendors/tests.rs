#![cfg(test)]

use std::collections::BTreeMap;
use std::future::IntoFuture as _;
use std::io;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::{LitellmParamsMode, Mode, ModeTarget};
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::generic_guardrail_contracts::{GuardrailInputType, GuardrailMessage};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::hook_registry::kind::HookKind;
use betterlite_guardrails::hook_registry::wire;
use betterlite_guardrails::ovalix::environment::OvalixConfigError;
use betterlite_guardrails::unified_dispatch::flags::{
    STREAMING_BUFFER_UNTIL_MODERATED, STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE,
};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::super::classes::GuardrailClasses;
use super::super::live::LiveGuardrail;
use super::super::tests::test_ports::ports;
use super::super::tests::{caller, install, runtime};
use super::super::vendor_hook::VendorHook as _;

mod fixture;
mod units;
mod vendors;

struct EchoApply;

impl super::ApplyVendor for EchoApply {
    const CLASS: &'static str = "EchoApply";

    fn apply<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        _input_type: GuardrailInputType,
    ) -> super::HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move {
            data.insert("called".to_owned(), GuardrailValue::Boolean(true));
            Ok(inputs)
        })
    }
}

fn api_inputs(
    texts: Option<Vec<String>>,
    structured_messages: Option<Vec<GuardrailMessage>>,
    model: Option<String>,
) -> GuardrailApiInputs {
    GuardrailApiInputs {
        texts,
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages,
        model,
        stream_holdback_chars: None,
    }
}

#[rstest::rstest]
#[case::alice(
    wire::ALICE,
    "AliceGuardrail",
    "pre_call",
    (true, false, false, false)
)]
#[case::onyx(
    wire::ONYX,
    "OnyxGuardrail",
    "pre_call",
    (true, false, false, false)
)]
#[case::openai_moderation(
    wire::OPENAI_MODERATION,
    "OpenAIModerationGuardrail",
    "pre_call",
    (true, false, false, false)
)]
#[case::noma_v2(
    wire::NOMA_V2,
    "NomaV2Guardrail",
    "pre_call",
    (true, false, false, false)
)]
#[case::ovalix(
    wire::OVALIX,
    "OvalixGuardrail",
    "pre_call",
    (true, false, false, false)
)]
#[case::mcp_jwt_signer(
    wire::MCP_JWT_SIGNER,
    "MCPJWTSigner",
    "pre_mcp_call",
    (false, true, false, false)
)]
#[case::rubrik(
    wire::RUBRIK,
    "RubrikLogger",
    "pre_call",
    (true, false, false, false)
)]
#[case::azure_prompt_shield(
    wire::AZURE_PROMPT_SHIELD,
    "AzureContentSafetyPromptShieldGuardrail",
    "pre_call",
    (true, true, false, false)
)]
#[case::azure_text_moderations(
    wire::AZURE_TEXT_MODERATIONS,
    "AzureContentSafetyTextModerationGuardrail",
    "pre_call",
    (true, true, true, true)
)]
#[case::agent_365(
    wire::AGENT_365,
    "Agent365Guardrail",
    "pre_mcp_call",
    (false, true, false, false)
)]
#[tokio::test]
async fn scan_held_vendor_kinds_build_with_litellm_classes_and_overrides(
    #[case] kind: &str,
    #[case] class_name: &str,
    #[case] mode: &str,
    #[case] expected: (bool, bool, bool, bool),
) {
    let params = format!(
        r#"{{"guardrail":"{kind}","mode":"{mode}","api_key":"test-key","api_base":"http://127.0.0.1:1","guard_name":"scan-test","tenant_id":"tenant","client_id":"client","client_secret":"secret","auth_token":"token","tracker_api_base":"http://127.0.0.1:1","tracker_api_key":"test-key","application_id":"test-app","pre_checkpoint_id":"pre-1","post_checkpoint_id":"post-1","default_on":true}}"#
    );
    let id = format!("scan-{}", kind.replace('/', "-"));
    let (held, store) = runtime(ports());
    install(&held, &id, &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live(&id).await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("{kind} did not build as a vendor hook");
    };
    let overrides = hook.overrides();
    assert_eq!(hook.class_name(), class_name, "{kind}");
    assert_eq!(
        (
            overrides.apply_guardrail,
            overrides.request.pre_call,
            overrides.post_call.success,
            overrides.streaming.chunk,
        ),
        expected,
        "{kind}"
    );
}

#[tokio::test]
async fn scan_mcp_jwt_signer_writes_its_bearer_header_back_to_hook_data() {
    let (held, store) = runtime(ports());
    let params = r#"{"guardrail":"mcp_jwt_signer","mode":"pre_mcp_call","api_key":"test-key","api_base":"https://mcp.example","guard_name":"signer","auth_token":"token"}"#;
    install(&held, "signer", params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("signer").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("MCP JWT signer did not build as a vendor hook");
    };
    let mut data: Object = serde_json::from_str(
        r#"{"mcp_tool_name":"search","extra_headers":{"x-trace":"trace-id"}}"#,
    )
    .unwrap();
    hook.pre_call(&caller(), &mut data, "call_mcp_tool")
        .await
        .unwrap();

    let GuardrailValue::Object(headers) = &data["extra_headers"] else {
        panic!("signer did not keep its extra headers");
    };
    let Some(GuardrailValue::Text(authorization)) = headers.get("Authorization") else {
        panic!("signer did not write an Authorization header");
    };
    assert!(authorization.starts_with("Bearer "));
    assert_eq!(
        headers.get("x-trace"),
        Some(&GuardrailValue::Text("trace-id".to_owned()))
    );
}

#[tokio::test]
async fn scan_azure_text_moderation_returns_a_block_frame_for_a_flagged_chunk() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let answer = |_uri: Uri, _headers: HeaderMap, _body: Bytes| async {
        (
            StatusCode::OK,
            [("content-type", "application/json")],
            r#"{"categoriesAnalysis":[{"category":"Hate","severity":2}]}"#,
        )
    };
    let mut server = JoinSet::<io::Result<()>>::new();
    server.spawn(axum::serve(listener, Router::new().fallback(answer)).into_future());

    let (held, store) = runtime(ports());
    let params = format!(
        r#"{{"guardrail":"{}","mode":"pre_call","api_key":"azure-key","api_base":"http://{address}"}}"#,
        wire::AZURE_TEXT_MODERATIONS
    );
    install(&held, "azure-stream", &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("azure-stream").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("Azure text moderation did not build as a vendor hook");
    };
    let returned = hook.streaming_chunk(&caller(), "flagged").await.unwrap();

    assert!(returned.unwrap().starts_with("data: "));
    server.shutdown().await;
}

#[test]
fn scan_port_helpers_distinguish_absent_null_and_invalid_values() {
    assert_eq!(super::timeout_param(None, "timeout").unwrap(), None);
    assert_eq!(
        super::timeout_param(Some(&GuardrailValue::Null), "timeout").unwrap(),
        None
    );
    super::timeout_param(Some(&GuardrailValue::Text("bad".to_owned())), "timeout").unwrap_err();

    let mut extra = OpaqueParams::default();
    assert_eq!(super::extra_text(&extra, "api_key").unwrap(), None);
    extra.0.insert("api_key".to_owned(), GuardrailValue::Null);
    assert_eq!(super::extra_text(&extra, "api_key").unwrap(), None);
    extra.0.insert(
        "api_key".to_owned(),
        GuardrailValue::Text("secret".to_owned()),
    );
    assert_eq!(
        super::extra_text(&extra, "api_key").unwrap().as_deref(),
        Some("secret")
    );
    extra
        .0
        .insert("api_key".to_owned(), GuardrailValue::Boolean(true));
    super::extra_text(&extra, "api_key").unwrap_err();
}

#[test]
fn scan_shared_helpers_preserve_values() {
    assert_eq!(super::duration_from_seconds(None, "timeout").unwrap(), None);
    assert_eq!(
        super::duration_from_seconds(Some(2.5_f64), "timeout").unwrap(),
        Some(Duration::from_millis(2500))
    );
    super::duration_from_seconds(Some(-1.0_f64), "timeout").unwrap_err();

    let mut extra = OpaqueParams::default();
    assert_eq!(super::extra_value(&extra, "api_key"), None);
    extra.0.insert(
        "api_key".to_owned(),
        GuardrailValue::Text("secret".to_owned()),
    );
    assert_eq!(
        super::extra_value(&extra, "api_key"),
        Some(GuardrailValue::Text("secret".to_owned()))
    );
    let data: Object = serde_json::from_str(r#"{"call":"call-id","wrong":true}"#).unwrap();
    assert_eq!(
        super::object_text(&data, "call").as_deref(),
        Some("call-id")
    );
    assert_eq!(super::object_text(&data, "wrong"), None);
    let restored_data: Object = super::convert(&data).unwrap();
    assert_eq!(restored_data, data);
}

#[test]
fn scan_mode_names_collect_one_many_and_tagged_targets() {
    assert_eq!(
        super::mode_names(&LitellmParamsMode::One("pre_call".to_owned())),
        ["pre_call"]
    );
    assert_eq!(
        super::mode_names(&LitellmParamsMode::Many(vec![
            "pre_call".to_owned(),
            "post_call".to_owned(),
        ])),
        ["pre_call", "post_call"]
    );

    let mode = LitellmParamsMode::Tagged(Mode {
        tags: BTreeMap::from([
            ("a".to_owned(), ModeTarget::One("pre_call".to_owned())),
            (
                "b".to_owned(),
                ModeTarget::Many(vec!["post_call".to_owned(), "during_call".to_owned()]),
            ),
        ]),
        default: Some(ModeTarget::One("fallback".to_owned())),
    });
    assert_eq!(
        super::mode_names(&mode),
        ["pre_call", "post_call", "during_call", "fallback"]
    );
}

#[test]
fn scan_restore_inputs_drops_only_empty_lists_the_caller_did_not_send() {
    let restored = super::restore_inputs(
        api_inputs(Some(Vec::new()), Some(Vec::new()), None),
        &api_inputs(None, None, None),
    );
    assert_eq!(restored.texts, None);
    assert_eq!(restored.structured_messages, None);
    let kept = super::restore_inputs(
        api_inputs(Some(Vec::new()), Some(Vec::new()), None),
        &api_inputs(Some(Vec::new()), Some(Vec::new()), None),
    );
    assert_eq!(kept.texts, Some(Vec::new()));
    assert_eq!(kept.structured_messages, Some(Vec::new()));
}

#[tokio::test]
async fn scan_build_refuses_a_kind_that_is_not_a_scan_vendor() {
    let params: LitellmParams =
        serde_json::from_str(r#"{"guardrail": "noma", "mode": "pre_call"}"#).unwrap();
    let base = GuardrailBase::new(GuardrailSettings::default(), false).unwrap();
    let refused = super::build(&ports(), &HookKind::Noma(Box::new(params)), &base)
        .await
        .err();
    assert!(matches!(
        refused,
        Some(ClassBuildError::ScanVendor(ScanVendorError::NotScanVendor))
    ));
}

#[test]
fn scan_vendor_errors_keep_startup_classification() {
    let invalid = ScanVendorError::InvalidParam {
        field: "model",
        detail: "unknown".to_owned(),
    };
    let missing_ovalix = ScanVendorError::Ovalix(OvalixConfigError {
        missing: Vec::new(),
    });
    assert!(invalid.skips_startup());
    assert!(!missing_ovalix.skips_startup());
    assert!(!ScanVendorError::NotScanVendor.skips_startup());
    assert!(ClassBuildError::ScanVendor(invalid).skips_startup());
    assert!(!ClassBuildError::ScanVendor(missing_ovalix).skips_startup());
}

#[tokio::test]
async fn scan_vendor_apply_wrapper_forwards_and_uses_apply_only_overrides() {
    let hook = super::VendorApply(EchoApply);
    assert_eq!(hook.class_name(), "EchoApply");
    let overrides = hook.overrides();
    assert!(overrides.apply_guardrail);
    assert!(!overrides.request.pre_call);
    assert!(!overrides.post_call.success);
    assert!(!overrides.streaming.chunk);

    let inputs = api_inputs(Some(vec!["preserve me".to_owned()]), None, None);
    let mut data = Object::default();
    let returned = hook
        .apply_guardrail(inputs.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(returned, inputs);
    assert_eq!(data.get("called"), Some(&GuardrailValue::Boolean(true)));
}

#[tokio::test]
async fn scan_onyx_apply_returns_inputs_through_the_live_vendor_hook() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let answer = |_uri: Uri, _headers: HeaderMap, _body: Bytes| async {
        (
            StatusCode::OK,
            [("content-type", "application/json")],
            r#"{"allowed":true}"#,
        )
    };
    let mut server = JoinSet::<io::Result<()>>::new();
    server.spawn(axum::serve(listener, Router::new().fallback(answer)).into_future());

    let (held, store) = runtime(ports());
    let params = format!(
        r#"{{"guardrail":"{}","mode":"pre_call","api_key":"onyx-key","api_base":"http://{address}"}}"#,
        wire::ONYX
    );
    install(&held, "onyx-apply", &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("onyx-apply").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("Onyx did not build as a vendor hook");
    };
    let inputs: GuardrailApiInputs =
        serde_json::from_str(r#"{"texts":["allow me"],"model":"gpt-4o"}"#).unwrap();
    let returned = hook
        .apply_guardrail(
            inputs.clone(),
            &mut Object::default(),
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();

    assert_eq!(returned, inputs);
    server.shutdown().await;
}

#[rstest::rstest]
#[case::ovalix(wire::OVALIX)]
#[case::rubrik(wire::RUBRIK)]
#[tokio::test]
async fn scan_ovalix_and_rubrik_apply_preserve_empty_input_shapes(#[case] kind: &str) {
    let (held, store) = runtime(ports());
    let params = format!(
        r#"{{"guardrail":"{kind}","mode":"pre_call","tracker_api_base":"http://127.0.0.1:1","tracker_api_key":"tracker-key","application_id":"scan-app","pre_checkpoint_id":"pre-1","post_checkpoint_id":"post-1","api_key":"rubrik-key","api_base":"http://127.0.0.1:1","name":"scan-rubrik"}}"#
    );
    let id = format!("scan-{kind}");
    install(&held, &id, &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live(&id).await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("{kind} did not build as a vendor hook");
    };
    let inputs = api_inputs(Some(Vec::new()), None, Some("gpt-4o".to_owned()));
    let returned = hook
        .apply_guardrail(
            inputs.clone(),
            &mut Object::default(),
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();

    assert_eq!(returned, inputs, "{kind}");
}

#[tokio::test]
async fn scan_azure_apply_and_post_call_forward_no_text_inputs() {
    let (held, store) = runtime(ports());
    let params = format!(
        r#"{{"guardrail":"{}","mode":"pre_call","api_key":"azure-key","api_base":"http://127.0.0.1:1"}}"#,
        wire::AZURE_TEXT_MODERATIONS
    );
    install(&held, "azure-empty", &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("azure-empty").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("Azure text moderation did not build as a vendor hook");
    };
    let inputs = api_inputs(None, None, Some("gpt-4o".to_owned()));
    let returned = hook
        .apply_guardrail(
            inputs.clone(),
            &mut Object::default(),
            GuardrailInputType::Request,
            None,
        )
        .await
        .unwrap();
    let mut response = GuardrailValue::Null;
    let post_call = hook
        .post_call_success(None, &mut Object::default(), &mut response)
        .await
        .unwrap();

    assert_eq!(returned, inputs);
    assert_eq!(post_call, None);
}

#[rstest::rstest]
#[case::unset("", false, 5_u64)]
#[case::configured(
    r#""streaming_end_of_stream_only":true,"streaming_sampling_rate":2,"#,
    true,
    2_u64
)]
#[tokio::test]
async fn streaming_attributes_answer_the_held_openai_moderation_settings(
    #[case] extra: &str,
    #[case] end_of_stream_only: bool,
    #[case] sampling_rate: u64,
) {
    let params = format!(
        r#"{{"guardrail":"{}","mode":"pre_call",{extra}"api_key":"test-key","api_base":"http://127.0.0.1:1"}}"#,
        wire::OPENAI_MODERATION
    );
    let (held, store) = runtime(ports());
    install(&held, "moderation-stream", &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("moderation-stream").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("OpenAI moderation did not build as a vendor hook");
    };
    assert_eq!(
        hook.streaming_attributes(),
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(end_of_stream_only),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(sampling_rate),
            ),
        ])
    );
}

#[tokio::test]
async fn streaming_attributes_answer_rubrik_fixed_flags_whatever_the_config_says() {
    let params = format!(
        r#"{{"guardrail":"{}","mode":"pre_call","streaming_end_of_stream_only":false,"streaming_buffer_until_moderated":false,"api_key":"rubrik-key","api_base":"http://127.0.0.1:1"}}"#,
        wire::RUBRIK
    );
    let (held, store) = runtime(ports());
    install(&held, "rubrik-stream", &params).await;
    let classes = GuardrailClasses::new(held, store);
    let live = classes.live("rubrik-stream").await.unwrap();
    let LiveGuardrail::Vendor(hook) = live.as_ref() else {
        panic!("Rubrik did not build as a vendor hook");
    };
    assert_eq!(
        hook.streaming_attributes(),
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(true),
            ),
            (
                STREAMING_BUFFER_UNTIL_MODERATED.to_owned(),
                GuardrailValue::Boolean(true),
            ),
        ])
    );
}

#[test]
fn streaming_attributes_are_empty_for_a_plain_apply_vendor() {
    assert_eq!(
        super::VendorApply(EchoApply).streaming_attributes(),
        BTreeMap::new()
    );
}

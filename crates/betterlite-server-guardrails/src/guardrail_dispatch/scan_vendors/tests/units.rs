use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::scan_vendor_error::ScanVendorError;
use betterlite_guardrails::mcp_jwt_signer::sign_request::HookData;
use betterlite_guardrails::mcp_token_claims::auth_identity;
use betterlite_guardrails::openai_moderation::ModerationModel;
use betterlite_guardrails::ovalix::CallHook;
use betterlite_prompts::arguments::json::Json;
use secrecy::ExposeSecret as _;

use super::super::{jwt_signer, openai_moderation, ovalix};

#[test]
fn scan_openai_moderation_reads_its_sampling_rate_model_and_clock() {
    assert_eq!(openai_moderation::sampling_rate(None).unwrap(), None);
    assert_eq!(openai_moderation::sampling_rate(Some(3)).unwrap(), Some(3));
    let negative = openai_moderation::sampling_rate(Some(-1)).unwrap_err();
    assert!(
        matches!(
            negative,
            ScanVendorError::OutOfRange {
                field: "streaming_sampling_rate",
                value: -1,
                ..
            }
        ),
        "{negative:?}"
    );

    assert_eq!(openai_moderation::moderation_model(None).unwrap(), None);
    assert_eq!(
        openai_moderation::moderation_model(Some("omni-moderation-latest")).unwrap(),
        Some(ModerationModel::OmniModerationLatest)
    );
    assert_eq!(
        openai_moderation::moderation_model(Some("text-moderation-latest")).unwrap(),
        Some(ModerationModel::TextModerationLatest)
    );
    let unknown = openai_moderation::moderation_model(Some("other")).unwrap_err();
    assert!(
        matches!(&unknown, ScanVendorError::InvalidParam { field: "model", detail } if detail == "other"),
        "{unknown:?}"
    );

    assert!(openai_moderation::unix_now() > Duration::from_secs(1_700_000_000));
}

#[test]
fn scan_ovalix_call_hooks_keep_each_named_hook_once() {
    let many = LitellmParamsMode::Many(vec![
        "pre_call".to_owned(),
        "post_call".to_owned(),
        "pre_call".to_owned(),
        "during_call".to_owned(),
    ]);
    assert_eq!(
        ovalix::call_hooks(&many),
        [CallHook::PreCall, CallHook::PostCall]
    );
    let one = LitellmParamsMode::One("post_call".to_owned());
    assert_eq!(ovalix::call_hooks(&one), [CallHook::PostCall]);
}

#[test]
fn scan_mcp_jwt_signer_reads_extra_headers_and_writes_signed_data_back() {
    let data: Object = serde_json::from_str(r#"{"extra_headers":{"a":"b","n":1}}"#).unwrap();
    assert_eq!(
        jwt_signer::extra_headers(&data),
        Some(BTreeMap::from([("a".to_owned(), "b".to_owned())]))
    );
    assert_eq!(jwt_signer::extra_headers(&Object::default()), None);

    let mut written = Object::default();
    jwt_signer::write_back(
        &mut written,
        HookData {
            tool_name: Some("search".to_owned()),
            incoming_bearer_token: None,
            extra_headers: Some(BTreeMap::from([("h".to_owned(), "v".to_owned())])),
        },
    );
    assert_eq!(
        written.get("mcp_tool_name"),
        Some(&GuardrailValue::Text("search".to_owned()))
    );
    let Some(GuardrailValue::Object(headers)) = written.get("extra_headers") else {
        panic!("write_back did not store the headers");
    };
    assert_eq!(
        headers.get("h"),
        Some(&GuardrailValue::Text("v".to_owned()))
    );

    assert!(jwt_signer::unix_now() > 1_700_000_000_i64);
}

#[test]
fn scan_mcp_jwt_signer_reads_the_key_identity_and_incoming_claims() {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(
        r#"{"user_id":"user-1","user_email":"user@example.com","team_id":"team-1","org_id":"org-1","api_key":"sk-test","jwt_claims":{"sub":"idp-sub"}}"#,
    )
    .unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();

    let (auth, claims) = auth_identity(&key).unwrap();

    assert_eq!(auth.user_id.as_deref(), Some("user-1"));
    assert_eq!(auth.user_email.as_deref(), Some("user@example.com"));
    assert_eq!(auth.team_id.as_deref(), Some("team-1"));
    assert_eq!(auth.org_id.as_deref(), Some("org-1"));
    assert!(!auth.api_key.unwrap().expose_secret().is_empty());
    assert_eq!(
        claims.unwrap().get("sub"),
        Some(&Json::Text("idp-sub".to_owned()))
    );
}

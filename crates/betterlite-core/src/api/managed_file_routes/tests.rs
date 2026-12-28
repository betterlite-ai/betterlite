#![cfg(test)]

use super::provider::Provider;
use super::{admit, target};
use crate::api::file_credentials::routing::RoutingOutcome;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use std::collections::BTreeMap;

const MANAGED: &str = "bGl0ZWxsbV9wcm94eTpm";

#[test]
fn plain_provider_name_is_a_hint() {
    let name = String::from("unknown-provider");
    let provider = Provider::from(&name);
    assert_eq!(provider, Provider::Hint(name.as_str()));
    assert_eq!(provider.validate().unwrap_err().exception().status, 500);
}

#[rstest]
#[case::ordinary("s3://bucket/key", "internal_user", false, 403)]
#[case::viewer("gs://bucket/key", "proxy_admin_viewer", false, 403)]
#[case::admin("s3://bucket/key", "proxy_admin", false, 200)]
#[case::upper("S3://bucket/key", "internal_user", false, 200)]
#[case::space(" gs://x", "internal_user", false, 200)]
#[case::required("gs://bucket/key", "internal_user", true, 400)]
#[case::plain("f", "proxy_admin", true, 400)]
#[case::unavailable(MANAGED, "proxy_admin", true, 500)]
#[case::legacy(MANAGED, "internal_user", false, 200)]
#[tokio::test]
async fn cloud_delete_role_gate(
    #[case] id: &str,
    #[case] role: &str,
    #[case] required: bool,
    #[case] status: u16,
) {
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"worker","auth_method":"api_key"}"#,
    )
    .unwrap();
    let fields = BTreeMap::from([("user_role".to_owned(), JsonData::String(role.to_owned()))]);
    principal.source_key.0 = Some(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap());
    let refused = admit(id, &principal, required).await.err();
    assert_eq!(refused.as_ref().map_or(200, |error| error.status), status);
    if let Some(error) = refused {
        assert_eq!(error.param, None);
        assert_eq!(error.code, status.to_string());
        match status {
            403 => {
                assert_eq!(error.error_type, "permission_error");
                assert_eq!(
                    error.message,
                    "Raw cloud storage file ids can only be deleted by a proxy admin key. Use the LiteLLM managed file id returned when the file was created."
                );
            }
            500 => assert_eq!(
                error.message,
                "Managed resource ownership validation is unavailable."
            ),
            400 => assert_eq!(error.error_type, "invalid_request_error"),
            _ => panic!("unexpected failure"),
        }
    }
}

#[test]
fn delete_managed_gate() {
    let mut data = JsonObject::from([("file_id".to_owned(), Json::Text(MANAGED.to_owned()))]);
    let failure = target(&mut data, MANAGED, "other", &RoutingOutcome::default()).unwrap_err();
    assert_eq!(failure.status, 500);
    assert_eq!(failure.message, "Managed files hook not found");
    let routed = RoutingOutcome {
        use_model_routing: true,
        model: Some("m".to_owned()),
        original_file_id: None,
        credentials: Some(JsonObject::from([(
            "custom_llm_provider".to_owned(),
            Json::Text("openai".to_owned()),
        )])),
    };
    let choice = target(&mut data, MANAGED, "other", &routed).unwrap();
    assert_eq!(choice.provider, "openai");
    assert_eq!(choice.file_id, MANAGED);
    assert!(
        choice
            .trusted
            .unwrap()
            .values
            .contains_key("custom_llm_provider")
    );
    assert!(!data.contains_key("custom_llm_provider"));
    let plain = target(&mut data, "f", "azure", &RoutingOutcome::default()).unwrap();
    assert_eq!(plain.file_id, "f");
    assert_eq!(plain.provider, "azure");
    assert!(plain.trusted.is_none());
    assert!(!data.contains_key("file_id"));
}

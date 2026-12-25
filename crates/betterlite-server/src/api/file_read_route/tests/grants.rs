#![cfg(test)]

use betterlite_config::sections::database_reencryption::DEFAULT_RECURSE_DEPTH;
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant as _};

use super::super::production::catalog::{ConfigCatalog, ConfigGrants};
use super::support;

#[tokio::test]
async fn configured_grants_allow_model_at_default_depth() {
    let caller = support::caller();
    let grants = ConfigGrants {
        max_recurse_depth: DEFAULT_RECURSE_DEPTH,
    };
    grants
        .authorize(&GrantRequest::<ConfigCatalog> {
            model: "other",
            llm_model_list: None,
            principal: &caller.principal,
            router: None,
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn configured_grants_preserve_model_denials() {
    let caller = support::context(r#"{"api_key":"sk-test","models":["routed"]}"#);
    let grants = ConfigGrants {
        max_recurse_depth: DEFAULT_RECURSE_DEPTH,
    };
    let error = grants
        .authorize(&GrantRequest::<ConfigCatalog> {
            model: "other",
            llm_model_list: None,
            principal: &caller.principal,
            router: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, "403");
    assert_eq!(error.error_type, "key_model_access_denied");
}

#[tokio::test]
async fn configured_grants_honor_zero_depth() {
    let caller = support::caller();
    let grants = ConfigGrants {
        max_recurse_depth: 0,
    };
    let error = grants
        .authorize(&GrantRequest::<ConfigCatalog> {
            model: "other",
            llm_model_list: None,
            principal: &caller.principal,
            router: None,
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, "401");
    assert_eq!(error.error_type, "auth_error");
    assert_eq!(
        error.message,
        "Authentication Error, Unable to parse model, max fallback depth exceeded - received model: other"
    );
}

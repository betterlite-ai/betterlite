#![cfg(test)]

use super::{MasterHarness, request, secret};
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::ports::KeyAccessEnforcer;
use crate::auth_key_validation::tests::support::{key, payload};
use crate::master_database_auth::ports::{MasterDatabaseDependencies, PresentedCredential};
use crate::master_database_auth::{master_database_auth, resolve_with_state};
use crate::resolved_key::auth::UserAPIKeyAuth;
use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

struct Rewrite;
#[async_trait]
impl KeyAccessEnforcer for Rewrite {
    async fn enforce(
        &self,
        _token: &UserAPIKeyAuth,
        request_data: &mut JsonObject,
        _route: &str,
    ) -> Result<(), AuthFailure> {
        request_data.insert("model".to_owned(), Json::Text("rewritten".to_owned()));
        Ok(())
    }
}

#[tokio::test]
async fn master_boundary_keeps_validation_mutations() {
    let harness = MasterHarness::text_master();
    harness.validation.set_user(
        "u",
        r#""metadata":{"scim_active":false},"model_max_budget":{"live":10}"#,
    );
    harness.resolver.returns(key(
        r#"{"token":"stored-hash","user_id":"u","user_model_max_budget":{"stale":1}}"#,
    ));
    let mut validation = harness.validation.deps(harness.options);
    validation.access = Some(&Rewrite);
    let dependencies = MasterDatabaseDependencies {
        master_key: &harness.master,
        enable_jwt_auth: false,
        resolver: &harness.resolver,
        cache: &harness.cache,
        validation: &validation,
    };
    let failed = Box::pin(resolve_with_state(
        &dependencies,
        request(PresentedCredential::Text(secret("sk-input"))),
    ))
    .await
    .unwrap_err();
    let identity = failed.identity.unwrap();
    assert_eq!(
        identity.extra.user_model_max_budget,
        Some(payload(r#"{"live":10}"#))
    );
    assert_eq!(
        failed.request_data.get("model"),
        Some(&Json::Text("rewritten".to_owned()))
    );
    assert_eq!(
        failed.source.to_string(),
        "User=u has been deactivated via SCIM. Keys owned by this user cannot be used."
    );
}

#[tokio::test]
async fn legacy_master_failure_is_unchanged() {
    let harness = MasterHarness::text_master();
    let validation = harness.validation.deps(harness.options);
    let dependencies = MasterDatabaseDependencies {
        master_key: &harness.master,
        enable_jwt_auth: false,
        resolver: &harness.resolver,
        cache: &harness.cache,
        validation: &validation,
    };
    let legacy = Box::pin(master_database_auth(
        &dependencies,
        request(PresentedCredential::Text(secret("invalid"))),
    ))
    .await
    .unwrap_err();
    let retained = Box::pin(resolve_with_state(
        &dependencies,
        request(PresentedCredential::Text(secret("invalid"))),
    ))
    .await
    .unwrap_err();
    assert_eq!(*legacy, *retained.source);
    assert!(retained.identity.is_none());
    assert!(retained.request_data.is_empty());
}

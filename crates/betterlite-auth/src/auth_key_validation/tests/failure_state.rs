#![cfg(test)]

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::ports::KeyAccessEnforcer;
use crate::auth_key_validation::validate_with_state;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::support::{DepsOptions, Harness, key, payload, validation_request};

struct Rewrite;

#[async_trait]
impl KeyAccessEnforcer for Rewrite {
    async fn enforce(
        &self,
        _token: &UserAPIKeyAuth,
        body: &mut JsonObject,
        _route: &str,
    ) -> Result<(), AuthFailure> {
        body.insert("model".to_owned(), Json::Text("resolved-model".to_owned()));
        Ok(())
    }
}

#[tokio::test]
async fn failure_retains_mutated_identity_and_body() {
    let harness = Harness::new();
    harness.set_user(
        "user-1",
        r#""metadata":{"scim_active":false},"model_max_budget":{"live":10}"#,
    );
    let mut deps = harness.deps(DepsOptions::default());
    deps.access = Some(&Rewrite);
    let failed = Box::pin(validate_with_state(
        &deps,
        validation_request(Some(key(
            r#"{"token":"sk-user","user_id":"user-1","user_model_max_budget":{"stale":1}}"#,
        ))),
    ))
    .await
    .unwrap_err();
    assert_eq!(
        failed.identity.unwrap().extra.user_model_max_budget,
        Some(payload(r#"{"live":10}"#))
    );
    assert_eq!(
        failed.request_data.get("model"),
        Some(&Json::Text("resolved-model".to_owned()))
    );
    assert_eq!(
        failed.source.to_string(),
        "User=user-1 has been deactivated via SCIM. Keys owned by this user cannot be used."
    );
}

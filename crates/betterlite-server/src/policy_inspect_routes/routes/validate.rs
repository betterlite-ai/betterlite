use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use betterlite_policy::validation::lookup::GuardrailRegistry;
use betterlite_policy::validation::types::PolicyValidationResponse;

use crate::auth::auth_identity::AuthContext;
use crate::policy_inspect_routes::PolicyInspectState;
use crate::policy_inspect_routes::error::PolicyInspectError;
use crate::policy_inspect_routes::request::decode_validate_request;

use super::manage;

pub(super) async fn validate_policy<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<PolicyValidationResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    let request = decode_validate_request(&body)?;
    manage(caller, "validate_policy", move |_auth| async move {
        tracing::debug!(
            "Validating policy configuration with {} policies",
            request.policies.len()
        );
        let validate_db = state.validator.database.is_some();
        Ok(state
            .validator
            .validate_policy_config(&request.policies, validate_db))
    })
    .await
    .map(Json)
}

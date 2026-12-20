use std::sync::PoisonError;

use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use betterlite_policy::inheritance::resolve_policy_guardrails;
use betterlite_policy::records::inspection::PolicyInfoResponse;
use betterlite_policy::validation::lookup::GuardrailRegistry;

use crate::policy_inspect_routes::PolicyInspectState;
use crate::policy_inspect_routes::error::PolicyInspectError;
use betterlite_server_base::auth_context::AuthContext;

use super::manage;

pub(super) async fn policy_info<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    caller: Option<Extension<AuthContext>>,
    Path(policy_name): Path<String>,
) -> Result<Json<PolicyInfoResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    manage(caller, "get_policy_info", move |_auth| async move {
        let policies = state
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !policies.initialized {
            return Err(PolicyInspectError::NotInitialized);
        }
        let Some(policy) = policies.policies.get(&policy_name) else {
            return Err(PolicyInspectError::PolicyNotFound { policy_name });
        };
        let resolved = resolve_policy_guardrails(&policy_name, &policies.policies, None);
        let response = PolicyInfoResponse::from_policy(&policy_name, policy, &resolved);
        drop(policies);
        Ok(response)
    })
    .await
    .map(Json)
}

use std::sync::PoisonError;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use betterlite_policy::matcher::get_matching_policies;
use betterlite_policy::records::inspection::PolicyTestResponse;
use betterlite_policy::resolver::guardrails::resolve_guardrails_for_context;
use betterlite_policy::validation::lookup::GuardrailRegistry;

use crate::policy_inspect_routes::PolicyInspectState;
use crate::policy_inspect_routes::error::PolicyInspectError;
use crate::policy_inspect_routes::request::decode_match_context;
use betterlite_server_base::auth_context::AuthContext;

use super::manage;

pub(super) async fn test_policy<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<PolicyTestResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    let context = decode_match_context(&body)?;
    manage(caller, "test_policy_matching", move |_auth| async move {
        let policies = state
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let attachments = state
            .attachments
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !policies.initialized {
            return Ok(PolicyTestResponse {
                context,
                matching_policies: Vec::new(),
                resolved_guardrails: Vec::new(),
                message: Some(PolicyInspectError::NotInitialized.to_string()),
            });
        }
        let matching_policies = get_matching_policies(&context, &attachments, &policies);
        let resolved_guardrails =
            resolve_guardrails_for_context(&context, &policies, &attachments, None);
        drop(policies);
        drop(attachments);
        Ok(PolicyTestResponse {
            context,
            matching_policies,
            resolved_guardrails,
            message: None,
        })
    })
    .await
    .map(Json)
}

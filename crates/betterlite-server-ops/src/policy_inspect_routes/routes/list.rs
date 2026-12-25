use std::sync::PoisonError;

use axum::Extension;
use axum::Json;
use axum::extract::State;
use betterlite_policy::inspection::summary::get_policies_summary;
use betterlite_policy::records::inspection::{
    PolicyGuardrailsResponse, PolicyListResponse, PolicyScopeResponse, PolicySummaryItem,
};
use betterlite_policy::validation::lookup::GuardrailRegistry;

use crate::policy_inspect_routes::PolicyInspectState;
use crate::policy_inspect_routes::error::PolicyInspectError;
use betterlite_server_base::auth_context::AuthContext;

use super::manage;

pub(super) async fn list_policies<Guardrails, Database>(
    State(state): State<PolicyInspectState<Guardrails, Database>>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<PolicyListResponse>, PolicyInspectError>
where
    Guardrails: GuardrailRegistry + Clone + Send + Sync + 'static,
    Database: Clone + Send + Sync + 'static,
{
    manage(caller, "list_policies", move |_auth| async move {
        let policies = state
            .policies
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let attachments = state
            .attachments
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let summary = get_policies_summary(&policies, &attachments);
        drop(policies);
        drop(attachments);
        // LiteLLM reads summary keys the summary never sets, so scope and guardrails stay empty
        let items = summary
            .policies
            .into_iter()
            .map(|(name, item)| {
                let summary_item = PolicySummaryItem {
                    inherit: item.inherit,
                    scope: PolicyScopeResponse::default(),
                    guardrails: PolicyGuardrailsResponse::default(),
                    resolved_guardrails: item.resolved_guardrails,
                    inheritance_chain: item.inheritance_chain,
                };
                (name, summary_item)
            })
            .collect();
        Ok(PolicyListResponse {
            policies: items,
            total_count: 0,
        })
    })
    .await
    .map(Json)
}

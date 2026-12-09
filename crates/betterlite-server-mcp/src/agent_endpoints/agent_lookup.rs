mod error;
mod tests;

use std::slice::{from_mut, from_ref};

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_core::agents::AgentResponse;
use betterlite_core::agents::json::AgentJson;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::{PROXY_ADMIN_ROLE, caller_identity};
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_management::management_effects::wrapper::default_management_auth;

use self::error::{DetailBody, LookupRefusal, feature_failure};
use crate::agent_credentials::response::redact_sensitive_agent_fields;
use crate::agent_endpoints::agent_listing::joins::attach_agent_keys;
use crate::agent_endpoints::agent_listing::state::AgentReadState;
use crate::agent_endpoints::agent_reads::access::{
    AgentAccessPolicy as _, AgentRegistryAccess as _,
};
use crate::agent_endpoints::agent_reads::convert::core_agent;
use crate::agent_endpoints::agent_reads::features::AgentFeatureGate as _;
use crate::agent_endpoints::agent_reads::{AgentListSettings as _, AgentReads as _};

// LiteLLM's get_agent_by_id: the feature check, the admin-view skip, the registry-then-database lookup, the spend refresh, keys and redaction.
pub async fn get_agent_by_id(
    State(state): State<AgentReadState>,
    Path(agent_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let auth = match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(auth) => auth,
        Err(source) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(DetailBody {
                    detail: source.to_string(),
                }),
            )
                .into_response();
        }
    };
    if let Err(feature_error) = state.features.check(&context.principal).await {
        return feature_failure(feature_error);
    }
    match lookup_body(&state, &auth, &context, &agent_id).await {
        Ok(agent) => Json(agent).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

async fn lookup_body(
    state: &AgentReadState,
    auth: &UserAPIKeyAuth,
    context: &AuthContext,
    agent_id: &str,
) -> Result<AgentJson, LookupRefusal> {
    if !user_api_key_has_admin_view(auth) && !state.access.allowed(agent_id, auth).await? {
        return Err(LookupRefusal::NotAllowed {
            agent_id: agent_id.to_owned(),
        });
    }
    if !state.reads.has_database() {
        return Err(LookupRefusal::NoDatabase);
    }
    let mut agent = find_agent(state, agent_id).await?;
    let registry = state.registry.as_ref();
    attach_agent_keys(from_mut(&mut agent), registry, state.reads.as_ref())
        .await
        .map_err(|source| LookupRefusal::Failed {
            detail: source.to_string(),
        })?;
    let identity = caller_identity(&context.principal).map_err(|source| LookupRefusal::Failed {
        detail: source.to_string(),
    })?;
    let is_admin = identity.user_role.as_deref() == Some(PROXY_ADMIN_ROLE);
    let jwt = state.settings.jwt_agent_settings();
    let redacted =
        redact_sensitive_agent_fields(from_ref(&agent), is_admin, jwt, state.masker.as_ref())
            .map_err(|source| LookupRefusal::Failed {
                detail: source.to_string(),
            })?;
    match redacted.into_iter().next() {
        Some(value) => Ok(value),
        None => Err(LookupRefusal::Failed {
            detail: String::from("the agent record was not redacted"),
        }),
    }
}

// The registry's object first (it resolves legacy ids), then the exact-id database row; an in-memory agent takes only the row's spend.
async fn find_agent(
    state: &AgentReadState,
    agent_id: &str,
) -> Result<AgentResponse, LookupRefusal> {
    let Some(policy_agent) = state.registry.get_agent_by_id(agent_id) else {
        return match state.reads.agent_row(agent_id).await {
            Ok(Some(row)) => Ok(row),
            Ok(None) => Err(LookupRefusal::NotFound {
                agent_id: agent_id.to_owned(),
            }),
            Err(source) => Err(LookupRefusal::Failed {
                detail: source.to_string(),
            }),
        };
    };
    let mut agent = core_agent(&policy_agent).map_err(|source| LookupRefusal::Failed {
        detail: source.to_string(),
    })?;
    match state.reads.agent_row(agent_id).await {
        Ok(Some(row)) => agent.spend = row.spend,
        Ok(None) => {}
        Err(source) => {
            return Err(LookupRefusal::Failed {
                detail: source.to_string(),
            });
        }
    }
    Ok(agent)
}

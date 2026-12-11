use std::collections::BTreeMap;

use betterlite_auth::agent_policy::ManagedAgentContext;
use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::auth_backend_dispatch::ports::{AuthError, AuthenticatedKey};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_claims::identity::IdentityClaims as _;
use betterlite_auth::jwt_claims::orgs::OrgClaims as _;
use betterlite_auth::jwt_keys::agent::NoRegisteredAgents;
use betterlite_auth::jwt_provisioning::user_info::{UserInfo, get_user_info};
use betterlite_auth::jwt_team_selection::agent::resolve_agent_id;
use betterlite_config::sections::auth_user_lookup::RbacRole;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::super::identity::{claim_failure, selection_failure};
use super::super::result::{BuilderResult, user_api_key_auth};
use super::{Backend, PolicyContext};

// The ids authorize_jwt reads after the policy checks: object id, user info, org, end user, RBAC overrides and the agent.
pub(super) fn identity_context(
    backend: &Backend,
    view: &JwtClaims<'_>,
    managed: Option<&ManagedAgentContext>,
    role: Option<RbacRole>,
    granted: Vec<String>,
) -> Result<PolicyContext, AuthError> {
    let object_id = view
        .object_id(None)
        .map_err(|error| AuthError::Failure(claim_failure(error)))?;
    let info = match managed {
        Some(agent) => managed_info(agent),
        None => get_user_info(view).map_err(|error| AuthError::Failure(claim_failure(error)))?,
    };
    let org_id = view
        .org_id(None)
        .map_err(|error| AuthError::Failure(claim_failure(error)))?;
    let end_user_id = view
        .end_user_id(None)
        .map_err(|error| AuthError::Failure(claim_failure(error)))?;
    let (team_id, user_id) = object_identity(role, object_id, info.user_id);
    let agent_id = match managed {
        Some(agent) => Some(agent.agent_id.clone()),
        None => {
            let lookup = backend
                .agent_lookup
                .as_deref()
                .unwrap_or(&NoRegisteredAgents);
            resolve_agent_id(view, lookup)
                .map_err(|error| AuthError::Failure(selection_failure(error)))?
        }
    };
    Ok(PolicyContext {
        scopes: granted,
        user_id,
        user_email: info.user_email,
        valid_user_email: info.valid_user_email,
        org_id,
        end_user_id,
        team_id,
        agent_id,
    })
}

pub(super) fn authenticated(result: BuilderResult) -> Result<AuthenticatedKey, AuthError> {
    let user_object = result.user_object.clone();
    let is_proxy_admin = result.is_proxy_admin;
    let token = user_api_key_auth(&result).map_err(AuthError::Failure)?;
    Ok(AuthenticatedKey {
        token,
        user_object,
        is_proxy_admin,
    })
}

fn managed_info(agent: &ManagedAgentContext) -> UserInfo {
    UserInfo {
        user_id: agent.user_id.clone(),
        user_email: None,
        valid_user_email: None,
    }
}

// A team-role token asserts its team id, an internal-user token its user id, and an admin token neither.
fn object_identity(
    role: Option<RbacRole>,
    object_id: Option<String>,
    user_id: Option<String>,
) -> (Option<String>, Option<String>) {
    match (role, object_id) {
        (Some(RbacRole::Team), Some(id)) => (Some(id), user_id),
        (Some(RbacRole::InternalUser), Some(id)) => (None, Some(id)),
        (Some(RbacRole::ProxyAdmin | RbacRole::Team | RbacRole::InternalUser) | None, _) => {
            (None, user_id)
        }
    }
}

pub(super) fn autonomous_result(
    token: &SecretString,
    claims: &VerifiedClaims,
    agent: &ManagedAgentContext,
) -> BuilderResult {
    BuilderResult {
        is_proxy_admin: false,
        team_id: None,
        team_object: None,
        user_id: None,
        user_email: None,
        user_object: None,
        org_id: None,
        end_user_id: None,
        token: token.clone(),
        team_membership: None,
        claims: claims.as_ref().clone(),
        agent_id: Some(agent.agent_id.clone()),
        managed: Some(agent.clone()),
    }
}

pub(super) fn requested_model(body: &JsonObject) -> Option<&str> {
    match body.get("model") {
        Some(Json::Text(model)) => Some(model.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

pub(super) fn btree_headers(headers: &IndexMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

pub(super) fn denied(status: u16, detail: &str) -> AuthError {
    AuthError::Failure(Box::new(AuthFailure::Http {
        detail: detail.to_owned(),
        param: None,
        status_code: status,
        invalid_virtual_key: false,
    }))
}

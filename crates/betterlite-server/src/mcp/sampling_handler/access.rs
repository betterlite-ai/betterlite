use std::collections::BTreeMap;

use betterlite_auth::auth_common_checks::context::team_aliases;
use betterlite_auth::auth_key_lookup::{KeyIdentity, key_identity};
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::auth_model_patterns::user_model::can_user_call_model;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::entity_model_access::key::can_key_call_model;
use betterlite_auth::entity_model_access::project::can_project_access_model;
use betterlite_auth::entity_model_access::team::{TeamAccessRequest, can_team_access_model};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_auth::team_budget_admission::TeamRequest;
use betterlite_auth::team_budget_admission::member_scope::check_team_member_model_access;
use betterlite_auth::team_budget_admission::sources::Membership;
use betterlite_auth::virtual_key_routes::caller::RouteCaller;
use betterlite_mcp::sampling_convert::response::SamplingErrorData;

use super::wiring::SamplingWiring;

const CREDENTIAL_DENIAL: &str = "Model access denied: sampling requires a valid LiteLLM API key or admin credential. OAuth-only sessions cannot trigger proxy model calls without explicit authorization.";

// _check_model_access: the key grant, then the team or user grant, then the project grant, first denial wins
pub async fn check_model_access(
    model: &str,
    wiring: &SamplingWiring<'_>,
    caller: &UserAPIKeyAuth,
) -> Option<SamplingErrorData> {
    let limits = account_limits(caller);
    let has_key = limits.hashed_api_key.is_some();
    let has_token = RouteCaller::of_key(caller).has_token;
    if !has_key && !has_token && !user_api_key_has_admin_view(caller) {
        return Some(SamplingErrorData {
            code: -1,
            message: CREDENTIAL_DENIAL.to_owned(),
        });
    }
    let requested = RequestedModels::One(model.to_owned());
    if let Err(error) = can_key_call_model(
        &requested,
        caller,
        wiring.access.context,
        wiring.access.teams,
    )
    .await
    {
        return Some(access_error(model, &error));
    }
    let identity = key_identity(caller);
    let has_team = identity.team_id.as_deref().is_some_and(|id| !id.is_empty());
    let has_user = identity.user_id.as_deref().is_some_and(|id| !id.is_empty());
    if has_team {
        if let Some(denial) = team_denial(&requested, &identity, caller, wiring, model).await {
            return Some(denial);
        }
    } else if has_user {
        if let Some(denial) = user_denial(&requested, &identity, wiring, model).await {
            return Some(denial);
        }
    }
    if let Some(project_id) = limits.project_id.filter(|id| !id.is_empty()) {
        return project_denial(&requested, project_id, wiring, model).await;
    }
    None
}

// a team read that fails only skips the team and its member scope, as the Python's swallowed except does
async fn team_denial(
    requested: &RequestedModels,
    identity: &KeyIdentity,
    caller: &UserAPIKeyAuth,
    wiring: &SamplingWiring<'_>,
    model: &str,
) -> Option<SamplingErrorData> {
    let Some(team_id) = identity
        .team_id
        .as_deref()
        .filter(|identifier| !identifier.is_empty())
    else {
        return None;
    };
    let entities = wiring.access.entities?;
    let team = entities.team(team_id).await.ok().flatten()?;
    let aliases = team_aliases(Some(caller));
    let key_aliases = BTreeMap::new();
    let access = TeamAccessRequest {
        team: Some(&team),
        team_aliases: &aliases,
        key_aliases: &key_aliases,
        lookup: wiring.access.teams,
    };
    if let Err(error) = can_team_access_model(requested, &access, wiring.access.context).await {
        return Some(access_error(model, &error));
    }
    if identity.user_id.as_deref().is_none_or(str::is_empty) {
        return None;
    }
    let admission = wiring.access.admission?;
    let member = TeamRequest {
        team: Some(&team),
        token: Some(caller),
        user_email: None,
        model: requested,
        membership: Membership::Unloaded,
    };
    check_team_member_model_access(admission, &member)
        .await
        .err()
        .map(|error| access_error(model, &EntityModelAccessError::from_member(error)))
}

async fn user_denial(
    requested: &RequestedModels,
    identity: &KeyIdentity,
    wiring: &SamplingWiring<'_>,
    model: &str,
) -> Option<SamplingErrorData> {
    let Some(user_id) = identity
        .user_id
        .as_deref()
        .filter(|identifier| !identifier.is_empty())
    else {
        return None;
    };
    let entities = wiring.access.entities?;
    let user = entities.user(user_id).await.ok().flatten()?;
    let aliases = BTreeMap::new();
    EntityModelAccessError::gate(can_user_call_model(
        requested,
        Some(&user),
        &aliases,
        wiring.access.context,
    ))
    .err()
    .map(|error| access_error(model, &error))
}

async fn project_denial(
    requested: &RequestedModels,
    project_id: &str,
    wiring: &SamplingWiring<'_>,
    model: &str,
) -> Option<SamplingErrorData> {
    let entities = wiring.access.entities?;
    let project = entities.project(project_id).await.ok().flatten()?;
    let aliases = BTreeMap::new();
    can_project_access_model(requested, Some(&project), &aliases, wiring.access.context)
        .err()
        .map(|error| access_error(model, &error))
}

// a denial keeps B747's safe client message; anything else carries the internal text after the prefix
fn access_error(model: &str, error: &EntityModelAccessError) -> SamplingErrorData {
    let message = match error.denial() {
        Some(denied) => denied.as_proxy_exception().message.clone(),
        None => format!(
            "Model access denied: the API key is not authorized to use model '{model}'. {error}"
        ),
    };
    SamplingErrorData { code: -1, message }
}

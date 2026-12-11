use std::collections::BTreeMap;
use std::fmt::Display;
use std::str::FromStr as _;

use betterlite_auth::agent_policy::{ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::identity_grants::team_grants::{TeamGrants, team_grants};
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::managed_admission::managed_token;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use secrecy::SecretString;
use serde::Serialize;

// JWTAuthBuilderResult: what authorize_jwt resolved, before user_api_key_auth_from_result turns it into a key.
#[derive(Clone, Debug)]
pub struct BuilderResult {
    pub is_proxy_admin: bool,
    pub team_id: Option<String>,
    pub team_object: Option<LiteLLMTeamTable>,
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub user_object: Option<LiteLLMUserTable>,
    pub org_id: Option<String>,
    pub end_user_id: Option<String>,
    pub token: SecretString,
    pub team_membership: Option<LiteLLMTeamMembership>,
    pub claims: TypedValue,
    pub agent_id: Option<String>,
    pub managed: Option<ManagedAgentContext>,
}

// user_api_key_auth_from_result: the role, ids, limits, team grants and managed context on one resolved key.
pub fn user_api_key_auth(result: &BuilderResult) -> Result<UserAPIKeyAuth, Box<AuthFailure>> {
    let role = user_role(result)?;
    let fields = key_fields(result, role)?;
    let key = managed_token(fields, result.managed.clone()).map_err(construction_failure)?;
    Ok(if is_delegated(result) {
        key.verified_delegation()
    } else {
        key
    })
}

// The role order LiteLLM applies: the admin flag, then a managed identity, then the user row's own role.
fn user_role(result: &BuilderResult) -> Result<UserRole, Box<AuthFailure>> {
    if result.is_proxy_admin {
        return Ok(UserRole::ProxyAdmin);
    }
    if result.managed.is_some() {
        return Ok(UserRole::InternalUser);
    }
    let Some(role) = result
        .user_object
        .as_ref()
        .and_then(|user| user.user_role.as_deref())
    else {
        return Ok(UserRole::InternalUser);
    };
    UserRole::from_str(role).map_err(|_error| {
        errors::missing(&format!(
            "the resolved user_role {role:?} is not a LiteLLM user role"
        ))
    })
}

#[derive(Serialize)]
struct KeyFields<'result> {
    user_role: UserRole,
    user_id: Option<&'result str>,
    user_email: Option<&'result str>,
    team_id: Option<&'result str>,
    org_id: Option<&'result str>,
    end_user_id: Option<&'result str>,
    agent_id: Option<&'result str>,
    jwt_claims: &'result TypedValue,
    user_tpm_limit: Option<i64>,
    user_rpm_limit: Option<i64>,
    user_model_max_budget: Option<&'result Payload>,
}

// The user's limits are read only for a non-admin caller with a row, as LiteLLM does; team grants follow the team object.
fn key_fields(
    result: &BuilderResult,
    role: UserRole,
) -> Result<BTreeMap<String, JsonData>, Box<AuthFailure>> {
    let limits = if result.is_proxy_admin {
        None
    } else {
        result.user_object.as_ref()
    };
    let (tpm, rpm, model_max) = limits.map_or((None, None, None), |user| {
        (
            user.tpm_limit,
            user.rpm_limit,
            user.model_max_budget.0.as_ref(),
        )
    });
    let fields = KeyFields {
        user_role: role,
        user_id: result.user_id.as_deref(),
        user_email: result.user_email.as_deref(),
        team_id: result.team_id.as_deref(),
        org_id: result.org_id.as_deref(),
        end_user_id: result.end_user_id.as_deref(),
        agent_id: result.agent_id.as_deref(),
        jwt_claims: &result.claims,
        user_tpm_limit: tpm,
        user_rpm_limit: rpm,
        user_model_max_budget: model_max,
    };
    let text = serde_json::to_string(&fields).map_err(construction_failure)?;
    let mut map = match serde_json::from_str::<JsonData>(&text).map_err(construction_failure)? {
        JsonData::Object(map) => map,
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => {
            return Err(errors::missing(
                "the resolved JWT identity did not serialize as an object",
            ));
        }
    };
    add_team_grants(&mut map, result)?;
    Ok(map)
}

fn add_team_grants(
    fields: &mut BTreeMap<String, JsonData>,
    result: &BuilderResult,
) -> Result<(), Box<AuthFailure>> {
    let Some(team) = result.team_object.as_ref() else {
        return Ok(());
    };
    let grants = team_grants(
        team,
        result.team_membership.as_ref(),
        result.user_id.as_deref(),
    );
    extend(fields, &grants)
}

fn extend(
    fields: &mut BTreeMap<String, JsonData>,
    grants: &TeamGrants,
) -> Result<(), Box<AuthFailure>> {
    let text = serde_json::to_string(grants).map_err(construction_failure)?;
    match serde_json::from_str::<JsonData>(&text).map_err(construction_failure)? {
        JsonData::Object(mut grants) => {
            fields.append(&mut grants);
            Ok(())
        }
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => Err(errors::missing(
            "the team grants did not serialize as an object",
        )),
    }
}

fn is_delegated(result: &BuilderResult) -> bool {
    result
        .managed
        .as_ref()
        .is_some_and(|agent| agent.mode == ManagedAgentMode::Delegated)
}

fn construction_failure<E>(error: E) -> Box<AuthFailure>
where
    E: Display,
{
    errors::missing(&format!(
        "the resolved JWT identity could not build a virtual key: {error}"
    ))
}

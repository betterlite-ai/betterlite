use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};

use self::body::{CONFIG_FIELD, INFO_FIELDS, InfoSet};
use self::caller::MemberRouterCaller;
use self::dependencies::MemberRouterServices;
use self::error::MemberRouterError;

pub mod body;
pub mod caller;
pub mod config;
pub mod dependencies;
pub mod error;
#[cfg(any(test, feature = "testing"))]
#[path = "member_router_writes/fixtures/mod.rs"]
pub mod fixtures;
mod tests;
mod write;

// KeyManagementRoutes.AUTO_ROUTER_MANAGE from LiteLLM's proxy types
const AUTO_ROUTER_MANAGE: &str = "/auto_router/manage";

// MemberAutoRouterWrite: the identity and configuration a member write may persist
#[derive(Clone)]
pub struct MemberAutoRouterWrite {
    pub actor: UserAPIKeyAuth,
    pub team_id: String,
    pub model_id: Option<String>,
    pub public_name: String,
    pub updated_at: Option<Timestamp>,
    pub config: JsonObject,
    pub default_model: Option<String>,
}

pub enum MemberRouterWriteRequest<'body> {
    Create(&'body JsonObject),
    Update {
        patch: &'body JsonObject,
        existing: &'body JsonObject,
    },
}

// authorize_member_auto_router_team, without the premium_user gate betterlite does not run
fn check_member_router_team(
    profile: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
) -> Result<(), MemberRouterError> {
    let user_id = profile.user_id.as_deref().filter(|id| !id.is_empty());
    let role_allowed = matches!(
        profile.user_role,
        Some(UserRole::InternalUser | UserRole::Team | UserRole::OrgAdmin)
    );
    let is_member = user_id.is_some_and(|id| {
        team.fields
            .base
            .members_with_roles
            .iter()
            .any(|member| member.base.user_id.as_deref() == Some(id))
    });
    let caller_team = profile.team_id.as_deref();
    let team_matches = caller_team.is_none()
        || caller_team == Some(UI_TEAM_ID)
        || caller_team == Some(team.fields.base.team_id.as_str());
    let permitted = team
        .fields
        .base
        .team_member_permissions
        .as_ref()
        .is_some_and(|permissions| permissions.iter().any(|item| item == AUTO_ROUTER_MANAGE));
    if role_allowed && is_member && team_matches && permitted && !team.fields.base.blocked {
        Ok(())
    } else {
        Err(MemberRouterError::TeamDenied)
    }
}

fn is_complexity_model(model: Option<&str>) -> bool {
    model.is_some_and(|name| {
        classify_strategy_router_model(name) == Some(StrategyRouterKind::Complexity)
    })
}

fn check_public_name(name: &str) -> Result<(), MemberRouterError> {
    let wildcard = name
        .chars()
        .any(|character| matches!(character, '*' | '?' | '[' | ']'));
    if name.is_empty() || name.trim() != name || wildcard || name.starts_with("model_name_") {
        return Err(MemberRouterError::InvalidName);
    }
    Ok(())
}

fn config_object(raw: &Json) -> Result<JsonObject, MemberRouterError> {
    match raw {
        Json::Object(fields) => Ok(fields.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_) => {
            Err(MemberRouterError::invalid(CONFIG_FIELD))
        }
    }
}

// the info check both writes share: the fields_set, the team, and on an update the row's own id
fn check_info(
    info: &InfoSet,
    team: &LiteLLMTeamTable,
    stored_id: Option<&str>,
    require_stored_id: bool,
) -> Result<(), MemberRouterError> {
    let restricted = info
        .fields_set
        .iter()
        .any(|field| !INFO_FIELDS.contains(&field.as_str()));
    let foreign_team = info
        .team_id
        .as_deref()
        .is_some_and(|team_id| team_id != team.fields.base.team_id.as_str());
    // ModelInfo generates an id in LiteLLM, so a patch's id never equals a stored row that has none
    let renamed_id = require_stored_id && (stored_id.is_none() || info.id.as_deref() != stored_id);
    if restricted || foreign_team || renamed_id {
        return Err(MemberRouterError::Ownership);
    }
    Ok(())
}

// authorize_member_auto_router_write: the team gate, the ownership rules, the config and its dependencies
pub async fn authorize_member_router_write(
    caller: &UserAPIKeyAuth,
    team: &LiteLLMTeamTable,
    request: &MemberRouterWriteRequest<'_>,
    services: &MemberRouterServices<'_>,
) -> Result<MemberAutoRouterWrite, MemberRouterError> {
    let profile = MemberRouterCaller::read(caller)?;
    check_member_router_team(&profile, team)?;
    match request {
        MemberRouterWriteRequest::Create(body) => {
            write::create_write(caller, &profile, team, body, services).await
        }
        MemberRouterWriteRequest::Update { patch, existing } => {
            let bodies = write::UpdateBodies { patch, existing };
            write::update_write(caller, &profile, team, bodies, services).await
        }
    }
}

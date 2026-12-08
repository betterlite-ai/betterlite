use std::collections::BTreeSet;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};

use crate::model_effective_fields::{decrypted_model, decrypted_text};

use self::body::{
    CREATE_TOP_FIELDS, InfoSet, STRATEGY_PARAM_FIELDS, StoredRow, config_of, default_model_of,
    info_of, object, outside, text,
};
use self::caller::MemberRouterCaller;
use self::config::validate_member_auto_router_config;
use self::dependencies::{MemberRouterServices, authorize_member_auto_router_dependencies};
use self::error::MemberRouterError;

pub mod body;
pub mod caller;
pub mod config;
pub mod dependencies;
pub mod error;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;

// KeyManagementRoutes.AUTO_ROUTER_MANAGE and UI_TEAM_ID from LiteLLM's proxy types
const AUTO_ROUTER_MANAGE: &str = "/auto_router/manage";
const UI_TEAM_ID: &str = "litellm-dashboard";
const DEFAULT_MODEL_FIELD: &str = "complexity_router_default_model";
const CONFIG_FIELD: &str = "complexity_router_config";
// updateDeployment's declared fields; a patch naming any of them joins the restricted-field check
const PATCH_TOP_FIELDS: [&str; 4] = ["model_name", "litellm_params", "model_info", "blocked"];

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
fn authorize_member_auto_router_team(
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
    let foreign_team = info
        .team_id
        .as_deref()
        .is_some_and(|team_id| team_id != team.fields.base.team_id);
    let renamed_id = require_stored_id && info.id.as_deref() != stored_id;
    if info.changes_restricted_fields() || foreign_team || renamed_id {
        return Err(MemberRouterError::Ownership);
    }
    Ok(())
}

async fn create_write(
    caller: &UserAPIKeyAuth,
    profile: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
    request: &JsonObject,
    services: &MemberRouterServices<'_>,
) -> Result<MemberAutoRouterWrite, MemberRouterError> {
    let fields_set: BTreeSet<String> = request.keys().cloned().collect();
    let params = object(request.get("litellm_params"))
        .ok_or_else(|| MemberRouterError::invalid("litellm_params"))?;
    let params_set: BTreeSet<String> = params.keys().cloned().collect();
    if outside(&fields_set, &CREATE_TOP_FIELDS) || outside(&params_set, &STRATEGY_PARAM_FIELDS) {
        return Err(MemberRouterError::ForbiddenFields);
    }
    let info = info_of(request).unwrap_or_else(|| InfoSet::parse(&JsonObject::new()));
    check_info(&info, team, None, false)?;
    let model = text(params.get("model"))
        .ok_or_else(|| MemberRouterError::invalid("litellm_params.model"))?;
    if !is_complexity_model(Some(model)) {
        return Err(MemberRouterError::NotComplexity);
    }
    let public_name =
        text(request.get("model_name")).ok_or_else(|| MemberRouterError::invalid("model_name"))?;
    check_public_name(public_name)?;
    let raw_config = config_of(params).ok_or(MemberRouterError::ConfigRequired)?;
    let config = validate_member_auto_router_config(&config_object(&raw_config)?)?;
    let default_model = default_model_of(params);
    authorize_member_auto_router_dependencies(
        &config,
        default_model.as_deref(),
        profile,
        team,
        services,
    )
    .await?;
    Ok(MemberAutoRouterWrite {
        actor: caller.clone(),
        team_id: team.fields.base.team_id.clone(),
        model_id: None,
        public_name: public_name.to_owned(),
        updated_at: None,
        config,
        default_model,
    })
}

async fn update_write(
    caller: &UserAPIKeyAuth,
    profile: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
    patch: &JsonObject,
    existing: &JsonObject,
    services: &MemberRouterServices<'_>,
) -> Result<MemberAutoRouterWrite, MemberRouterError> {
    let stored = StoredRow::parse(existing)?;
    if stored.created_by.as_deref() != profile.user_id.as_deref() {
        return Err(MemberRouterError::NotOwner);
    }
    let fields_set: BTreeSet<String> = PATCH_TOP_FIELDS
        .into_iter()
        .filter(|field| patch.contains_key(*field))
        .map(str::to_owned)
        .collect();
    let params = object(patch.get("litellm_params"));
    let params_set: BTreeSet<String> =
        params.map_or_else(BTreeSet::new, |fields| fields.keys().cloned().collect());
    // an updateDeployment's own fields_set excludes unknown top-level keys; params keeps every key it was sent
    if params.is_none()
        || outside(&fields_set, &CREATE_TOP_FIELDS)
        || outside(&params_set, &STRATEGY_PARAM_FIELDS)
    {
        return Err(MemberRouterError::ForbiddenFields);
    }
    if let Some(info) = info_of(patch) {
        check_info(&info, team, stored.info_id().as_deref(), true)?;
    }
    let existing_model = decrypted_model(services.cipher, stored.params.get("model"));
    let written = params
        .and_then(|fields| text(fields.get("model")))
        .map(str::to_owned)
        .or_else(|| existing_model.clone());
    if !is_complexity_model(written.as_deref()) || written != existing_model {
        return Err(MemberRouterError::NotComplexity);
    }
    let public_name = stored
        .team_public_name()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| stored.model_name.clone());
    check_public_name(&public_name)?;
    let renamed = text(patch.get("model_name"))
        .is_some_and(|name| name != public_name && name != stored.model_name);
    if renamed {
        return Err(MemberRouterError::Rename);
    }
    let raw_config = params
        .and_then(config_of)
        .or_else(|| config_of(&stored.params))
        .ok_or(MemberRouterError::ConfigRequired)?;
    let config = validate_member_auto_router_config(&config_object(&raw_config)?)?;
    let default_model = match params.and_then(default_model_of) {
        Some(model) => Some(model),
        None => default_model_of(&stored.params)
            .map(|model| decrypted_text(services.cipher, model.as_str(), DEFAULT_MODEL_FIELD)),
    };
    authorize_member_auto_router_dependencies(
        &config,
        default_model.as_deref(),
        profile,
        team,
        services,
    )
    .await?;
    Ok(MemberAutoRouterWrite {
        actor: caller.clone(),
        team_id: team.fields.base.team_id.clone(),
        model_id: stored.info_id(),
        public_name,
        updated_at: stored.updated_at,
        config,
        default_model,
    })
}

// authorize_member_auto_router_write: the team gate, the ownership rules, the config and its dependencies
pub async fn authorize_member_auto_router_write(
    caller: &UserAPIKeyAuth,
    team: &LiteLLMTeamTable,
    request: &MemberRouterWriteRequest<'_>,
    services: &MemberRouterServices<'_>,
) -> Result<MemberAutoRouterWrite, MemberRouterError> {
    let profile = MemberRouterCaller::read(caller)?;
    authorize_member_auto_router_team(&profile, team)?;
    match request {
        MemberRouterWriteRequest::Create(body) => {
            create_write(caller, &profile, team, body, services).await
        }
        MemberRouterWriteRequest::Update { patch, existing } => {
            update_write(caller, &profile, team, patch, existing, services).await
        }
    }
}

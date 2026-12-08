use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;

use crate::model_effective_fields::{decrypted_model, decrypted_text};

use super::body::{
    CREATE_TOP_FIELDS, DEFAULT_MODEL_FIELD, STRATEGY_PARAM_FIELDS, StoredRow, config_of, info_set,
    object, request_info_set, request_text, text,
};
use super::caller::MemberRouterCaller;
use super::config::validate_member_config;
use super::dependencies::{MemberRouterServices, authorize_router_dependencies};
use super::error::MemberRouterError;
use super::{
    MemberAutoRouterWrite, check_info, check_public_name, config_object, is_complexity_model,
};

// updateDeployment's declared fields; a patch naming any of them joins the restricted-field check
const PATCH_TOP_FIELDS: [&str; 4] = ["model_name", "litellm_params", "model_info", "blocked"];
const MODEL_FIELD: &str = "litellm_params.model";
const DEFAULT_MODEL_LOCATION: &str = "litellm_params.complexity_router_default_model";

fn has_forbidden(fields: &JsonObject, allowed: &[&str]) -> bool {
    fields
        .keys()
        .any(|field| !allowed.contains(&field.as_str()))
}

// every write's litellm_params must be an object that names only the strategy fields
fn write_params(fields: &JsonObject) -> Result<&JsonObject, MemberRouterError> {
    let params = object(fields.get("litellm_params")).ok_or(MemberRouterError::ForbiddenFields)?;
    if has_forbidden(params, &STRATEGY_PARAM_FIELDS) {
        return Err(MemberRouterError::ForbiddenFields);
    }
    Ok(params)
}

// the create body's allowed fields, and the params every write needs
fn create_params(request: &JsonObject) -> Result<&JsonObject, MemberRouterError> {
    if has_forbidden(request, &CREATE_TOP_FIELDS) {
        return Err(MemberRouterError::ForbiddenFields);
    }
    write_params(request)
}

// the create's model, name and configuration, each checked as a member field
fn create_identity(
    request: &JsonObject,
    params: &JsonObject,
) -> Result<(String, JsonObject, Option<String>), MemberRouterError> {
    let model = request_text(params.get("model"), MODEL_FIELD)?
        .ok_or_else(|| MemberRouterError::invalid(MODEL_FIELD))?;
    if !is_complexity_model(Some(model)) {
        return Err(MemberRouterError::NotComplexity);
    }
    let public_name = request_text(request.get("model_name"), "model_name")?
        .ok_or_else(|| MemberRouterError::invalid("model_name"))?
        .to_owned();
    check_public_name(&public_name)?;
    let raw_config = config_of(params).ok_or(MemberRouterError::ConfigRequired)?;
    let config = validate_member_config(&config_object(&raw_config)?)?;
    let default_model =
        request_text(params.get(DEFAULT_MODEL_FIELD), DEFAULT_MODEL_LOCATION)?.map(str::to_owned);
    Ok((public_name, config, default_model))
}

pub(super) async fn create_write(
    caller: &UserAPIKeyAuth,
    profile: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
    request: &JsonObject,
    services: &MemberRouterServices<'_>,
) -> Result<MemberAutoRouterWrite, MemberRouterError> {
    let params = create_params(request)?;
    let info = request_info_set(request.get("model_info"))?
        .unwrap_or_else(|| info_set(&JsonObject::new()));
    check_info(&info, team, None, false)?;
    let (public_name, config, default_model) = create_identity(request, params)?;
    authorize_router_dependencies(&config, default_model.as_deref(), profile, team, services)
        .await?;
    Ok(MemberAutoRouterWrite {
        actor: caller.clone(),
        team_id: team.fields.base.team_id.clone(),
        model_id: None,
        public_name,
        updated_at: None,
        config,
        default_model,
    })
}

// updateDeployment's own fields_set: only the declared fields a patch names, and the params it needs
fn patch_params(patch: &JsonObject) -> Result<&JsonObject, MemberRouterError> {
    let top_forbidden = PATCH_TOP_FIELDS
        .iter()
        .any(|field| patch.contains_key(*field) && !CREATE_TOP_FIELDS.contains(field));
    if top_forbidden {
        return Err(MemberRouterError::ForbiddenFields);
    }
    write_params(patch)
}

// the stored model stays a complexity router, and a patch may name only that same model
fn update_model(
    params: &JsonObject,
    stored_params: &JsonObject,
    cipher: &DbCipher,
) -> Result<(), MemberRouterError> {
    let existing_model = decrypted_model(cipher, stored_params.get("model"));
    let written = request_text(params.get("model"), MODEL_FIELD)?
        .map(str::to_owned)
        .or_else(|| existing_model.clone());
    if !is_complexity_model(written.as_deref()) || written != existing_model {
        return Err(MemberRouterError::NotComplexity);
    }
    Ok(())
}

fn update_public_name(patch: &JsonObject, stored: &StoredRow) -> Result<String, MemberRouterError> {
    // a stored empty name stays as given, so the name check refuses it like any other empty name
    let public_name = text(stored.info.get("team_public_model_name"))
        .map_or_else(|| stored.model_name.clone(), str::to_owned);
    check_public_name(&public_name)?;
    let renamed = request_text(patch.get("model_name"), "model_name")?
        .is_some_and(|name| name != public_name && name != stored.model_name);
    if renamed {
        return Err(MemberRouterError::Rename);
    }
    Ok(public_name)
}

// a patch's config wins; otherwise the stored config is validated and kept
fn update_config(
    params: &JsonObject,
    stored_params: &JsonObject,
) -> Result<JsonObject, MemberRouterError> {
    let raw_config = config_of(params)
        .or_else(|| config_of(stored_params))
        .ok_or(MemberRouterError::ConfigRequired)?;
    validate_member_config(&config_object(&raw_config)?)
}

// a patch's default model wins; otherwise the stored one is decrypted and kept
fn update_default_model(
    params: &JsonObject,
    stored_params: &JsonObject,
    cipher: &DbCipher,
) -> Result<Option<String>, MemberRouterError> {
    let written = request_text(params.get(DEFAULT_MODEL_FIELD), DEFAULT_MODEL_LOCATION)?;
    let stored = text(stored_params.get(DEFAULT_MODEL_FIELD))
        .map(|model| decrypted_text(cipher, model, DEFAULT_MODEL_LOCATION));
    Ok(written.map_or_else(|| stored, |model| Some(model.to_owned())))
}

// an update's two bodies: the patch the caller sends and the stored row it edits
pub(super) struct UpdateBodies<'body> {
    pub patch: &'body JsonObject,
    pub existing: &'body JsonObject,
}

pub(super) async fn update_write(
    caller: &UserAPIKeyAuth,
    profile: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
    bodies: UpdateBodies<'_>,
    services: &MemberRouterServices<'_>,
) -> Result<MemberAutoRouterWrite, MemberRouterError> {
    let UpdateBodies { patch, existing } = bodies;
    let stored = StoredRow::parse(existing)?;
    if stored.created_by.as_deref() != profile.user_id.as_deref() {
        return Err(MemberRouterError::NotOwner);
    }
    let params = patch_params(patch)?;
    if let Some(info) = request_info_set(patch.get("model_info"))? {
        check_info(&info, team, info_set(&stored.info).id.as_deref(), true)?;
    }
    update_model(params, &stored.params, services.cipher)?;
    let public_name = update_public_name(patch, &stored)?;
    let config = update_config(params, &stored.params)?;
    let default_model = update_default_model(params, &stored.params, services.cipher)?;
    authorize_router_dependencies(&config, default_model.as_deref(), profile, team, services)
        .await?;
    Ok(MemberAutoRouterWrite {
        actor: caller.clone(),
        team_id: team.fields.base.team_id.clone(),
        model_id: info_set(&stored.info).id,
        public_name,
        updated_at: stored.updated_at,
        config,
        default_model,
    })
}

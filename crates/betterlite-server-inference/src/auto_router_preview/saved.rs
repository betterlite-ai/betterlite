use super::{Error, Json, PreviewError, Request, text, transcode};
use betterlite_auth::{
    auth_model_patterns::decision::ModelAccessContext,
    auth_request_models::RequestedModels,
    entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model},
    resolved_key::auth::UserAPIKeyAuth,
    user_roles::UserRole,
};
use betterlite_server_base::router_dependencies::is_complexity_router_model;
use betterlite_server_management::member_router_writes::{
    body::{CONFIG_FIELD, DEFAULT_MODEL_FIELD, object},
    caller::MemberRouterCaller,
    dependencies::MemberCatalog,
    error::MemberRouterError,
};

pub async fn resolve(
    request: &mut Request,
    key: &UserAPIKeyAuth,
    catalog: &MemberCatalog<'_>,
    models: &ModelAccessContext<'_>,
    deps: &ResolvedDeps<'_>,
) -> Result<(), Error> {
    let Some(id) = &request.saved_model_id else {
        return Ok(());
    };
    let row = catalog
        .lookup()
        .get_deployment(id)
        .map_err(MemberRouterError::Lookup)
        .map_err(PreviewError::Member)?
        .filter(|row| !matches!(row.model_info.get("blocked"), Some(Json::Bool(true))))
        .cloned()
        .ok_or(PreviewError::Missing)?;
    let actor = MemberRouterCaller::read(key).map_err(PreviewError::Member)?;
    if actor.user_role != Some(UserRole::ProxyAdmin)
        && text(row.model_info.get("team_id")) != request.team_id.as_deref()
    {
        return Err(Error::Foreign);
    }
    let name = text(row.model_info.get("team_public_model_name")).unwrap_or(&row.model_name);
    let requested = RequestedModels::One(name.to_owned());
    can_key_call_resolved_model(&requested, key, models, deps)
        .await
        .map_err(MemberRouterError::Denied)
        .map_err(PreviewError::Member)?;
    let params = &row.litellm_params;
    if !is_complexity_router_model(text(params.get("model"))) {
        return Err(Error::WrongKind);
    }
    let config = object(params.get(CONFIG_FIELD)).ok_or(Error::WrongKind)?;
    request.config = transcode(config).map_err(|_error| Error::WrongKind)?;
    request.check()?;
    request.default_model = text(params.get(DEFAULT_MODEL_FIELD)).map(str::to_owned);
    request.router_name = row.model_name;
    Ok(())
}

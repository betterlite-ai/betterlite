use super::{Json, PreviewError, Request, checked, text};
use axum::http::StatusCode;
use betterlite_auth::{
    auth_model_patterns::decision::ModelAccessContext,
    auth_request_models::RequestedModels,
    entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model},
    resolved_key::auth::UserAPIKeyAuth,
    user_roles::UserRole,
};
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};
use betterlite_server_management::{
    member_router_writes::{
        body::{CONFIG_FIELD, DEFAULT_MODEL_FIELD, object},
        caller::MemberRouterCaller,
        dependencies::MemberCatalog,
        error::MemberRouterError,
    },
    model_write_fields::error::{Detail, Rejection},
};

#[derive(Debug, thiserror::Error)]
pub enum SavedError {
    #[error(transparent)]
    Access(#[from] PreviewError),
    #[error("Saved auto router belongs to a different team")]
    Foreign,
    #[error("Saved deployment is not a complexity auto router")]
    WrongKind,
}

impl SavedError {
    #[must_use]
    pub fn rejection(&self) -> Rejection {
        let status = match self {
            Self::Access(error) => return error.rejection(),
            Self::Foreign => StatusCode::FORBIDDEN,
            Self::WrongKind => StatusCode::BAD_REQUEST,
        };
        Rejection {
            status,
            detail: Detail::Message(self.to_string()),
        }
    }
}

impl Request {
    pub async fn resolve(
        &mut self,
        key: &UserAPIKeyAuth,
        catalog: &MemberCatalog<'_>,
        models: &ModelAccessContext<'_>,
        deps: &ResolvedDeps<'_>,
    ) -> Result<(), SavedError> {
        let Some(id) = &self.saved_model_id else {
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
            && text(row.model_info.get("team_id")) != self.team_id.as_deref()
        {
            return Err(SavedError::Foreign);
        }
        let name = text(row.model_info.get("team_public_model_name")).unwrap_or(&row.model_name);
        let requested = RequestedModels::One(name.to_owned());
        can_key_call_resolved_model(&requested, key, models, deps)
            .await
            .map_err(MemberRouterError::Denied)
            .map_err(PreviewError::Member)?;
        let params = &row.litellm_params;
        if text(params.get("model")).and_then(classify_strategy_router_model)
            != Some(StrategyRouterKind::Complexity)
        {
            return Err(SavedError::WrongKind);
        }
        let config = object(params.get(CONFIG_FIELD)).ok_or(SavedError::WrongKind)?;
        self.config = checked(config.clone())?;
        self.default_model = text(params.get(DEFAULT_MODEL_FIELD)).map(str::to_owned);
        self.router_name = row.model_name;
        Ok(())
    }
}

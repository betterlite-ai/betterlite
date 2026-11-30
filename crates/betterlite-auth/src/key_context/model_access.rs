use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;

use crate::auth_request_models::RequestedModels;
use crate::auth_request_models::catalog::CatalogError;
use crate::auth_resource_grants::fallback::FallbackRouteError;
use crate::entity_model_access::error::EntityModelAccessError;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::targets::{FallbackDepthError, request_fallback_target_names};

// B881's _normalize_claude_model and _resolve_router_settings_model_group_alias, both rewriting the body in place.
#[async_trait]
pub trait ModelNameRules: Send + Sync {
    async fn normalize(&self, request_data: &mut JsonObject) -> Result<(), CatalogError>;

    async fn resolve_alias(&self, request_data: &mut JsonObject) -> Result<(), CatalogError>;
}

// B881's _get_model_from_request_context, closed over the request's headers, query and dispatch context.
pub trait RequestModelSource: Send + Sync {
    fn model(&self, request_data: &JsonObject) -> Result<RequestedModels, CatalogError>;
}

// B886's can_key_call_model.
#[async_trait]
pub trait KeyModelAuthorizer: Send + Sync {
    async fn authorize(
        &self,
        model: &RequestedModels,
        token: &UserAPIKeyAuth,
    ) -> Result<(), EntityModelAccessError>;
}

// B749's is_valid_fallback_model, which routes the probe request as its source check.
#[async_trait]
pub trait FallbackRouteProbe: Send + Sync {
    async fn probe(&self, model: &str) -> Result<(), FallbackRouteError>;
}

#[derive(Debug, thiserror::Error)]
pub enum ModelAccessError {
    #[error(transparent)]
    Names(#[from] CatalogError),
    #[error(transparent)]
    Authorize(#[from] EntityModelAccessError),
    #[error(transparent)]
    Probe(#[from] FallbackRouteError),
    #[error(transparent)]
    FallbackDepth(#[from] FallbackDepthError),
}

pub struct ModelAccess<'access> {
    pub token: &'access UserAPIKeyAuth,
    pub request_data: &'access mut JsonObject,
    pub max_fallbacks: i64,
    pub names: &'access dyn ModelNameRules,
    pub models: &'access dyn RequestModelSource,
    pub authorizer: &'access dyn KeyModelAuthorizer,
    pub probe: &'access dyn FallbackRouteProbe,
}

pub async fn enforce_model_access(input: ModelAccess<'_>) -> Result<(), ModelAccessError> {
    input.names.normalize(input.request_data).await?;
    input.names.resolve_alias(input.request_data).await?;
    if !input.token.view.token.config.0.is_empty() {
        let model_list = input.token.view.token.config.0.get("model_list");
        tracing::debug!(model_list = ?model_list, "new llm router model list");
        return Ok(());
    }
    if input.token.view.token.models.iter().any(all_team_models) {
        return Ok(());
    }
    authorize_primary(&input).await?;
    let mut seen = BTreeSet::new();
    for name in request_fallback_target_names(input.request_data, input.max_fallbacks)? {
        if !seen.insert(name.clone()) {
            continue;
        }
        input
            .authorizer
            .authorize(&RequestedModels::One(name.clone()), input.token)
            .await?;
        input.probe.probe(&name).await?;
    }
    Ok(())
}

async fn authorize_primary(input: &ModelAccess<'_>) -> Result<(), ModelAccessError> {
    let model = input.models.model(input.request_data)?;
    if matches!(model, RequestedModels::None) {
        return Ok(());
    }
    input.authorizer.authorize(&model, input.token).await?;
    Ok(())
}

fn all_team_models(model: &JsonData) -> bool {
    matches!(model, JsonData::String(name) if name == "all-team-models")
}

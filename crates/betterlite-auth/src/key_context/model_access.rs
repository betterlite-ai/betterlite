use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;

use crate::auth_model_patterns::ALL_TEAM_MODELS;
use crate::auth_request_models::RequestedModels;
use crate::auth_request_models::catalog::CatalogError;
use crate::entity_model_access::error::EntityModelAccessError;
use crate::entity_model_access::grant::text_models;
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

// B749's routing failure keeps its proxy exception fields, which the caller writes into the response.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message)]
pub struct ProbeDenial(pub Box<ProxyException>);

// B749's is_valid_fallback_model, which routes the probe request as its source check.
#[async_trait]
pub trait FallbackRouteProbe: Send + Sync {
    async fn probe(&self, model: &str) -> Result<(), ProbeDenial>;
}

#[derive(Debug, thiserror::Error)]
pub enum ModelAccessError {
    #[error(transparent)]
    Names(#[from] CatalogError),
    #[error(transparent)]
    Authorize(#[from] EntityModelAccessError),
    #[error(transparent)]
    Probe(#[from] ProbeDenial),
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
    let ModelAccess {
        token,
        request_data,
        max_fallbacks,
        names,
        models: sources,
        authorizer,
        probe,
    } = input;
    names.normalize(request_data).await?;
    names.resolve_alias(request_data).await?;
    if !token.view.token.config.0.is_empty() {
        // config.get("model_list", []) logs an empty list when the key is absent
        let config = &token.view.token.config.0;
        let empty = JsonData::Array(Vec::new());
        let model_list = config.get("model_list").unwrap_or(&empty);
        tracing::debug!(model_list = ?model_list, "new llm router model list");
        return Ok(());
    }
    let granted = text_models(&token.view.token.models);
    if granted.iter().any(|name| name == ALL_TEAM_MODELS) {
        return Ok(());
    }
    let primary = sources.model(request_data)?;
    if !matches!(primary, RequestedModels::None) {
        authorizer.authorize(&primary, token).await?;
    }
    let mut seen = BTreeSet::new();
    for name in request_fallback_target_names(request_data, max_fallbacks)? {
        if !seen.insert(name.clone()) {
            continue;
        }
        authorizer
            .authorize(&RequestedModels::One(name.clone()), token)
            .await?;
        probe.probe(&name).await?;
    }
    Ok(())
}

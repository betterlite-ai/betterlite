use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_auth::key_context::model_access::ModelNameRules;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::auth::auth_context_sources::rewrite::{Markers, RewriteRule};
use crate::auth::auth_context_sources::selection::{Selection, select_model};
use crate::state::ServerState;

// _normalize_claude_model and _resolve_router_settings_model_group_alias over the request prepare already rewrote
pub(crate) struct ProductionNames {
    pub(crate) state: Arc<ServerState>,
    pub(crate) rule: Arc<RewriteRule>,
    pub(crate) markers: Mutex<Markers>,
    pub(crate) route: String,
    pub(crate) headers: JsonObject,
    pub(crate) query: JsonObject,
    pub(crate) raw_available: bool,
}

#[async_trait]
impl ModelNameRules for ProductionNames {
    async fn normalize(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        self.select(request_data).await
    }

    async fn resolve_alias(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        self.select(request_data).await
    }
}

impl ProductionNames {
    async fn select(&self, request_data: &mut JsonObject) -> Result<(), CatalogError> {
        let mut markers = self
            .markers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let raw_available = self.raw_available;
        let target = select_model(
            &self.state,
            &self.rule,
            &mut markers,
            Selection {
                route: &self.route,
                body: request_data,
                headers: &self.headers,
                query: &self.query,
                raw_available,
            },
        )
        .await?;
        *self.markers.lock().unwrap_or_else(PoisonError::into_inner) = markers;
        if let Some(model) = target {
            request_data.insert("model".to_owned(), Json::Text(model));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

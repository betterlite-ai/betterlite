use super::decode::SearchKind;
use crate::db_settings_reload::websearch_params::handler_params;
use crate::db_settings_reload::{
    SettingsReloadError, SettingsReloader,
    ports::{SemanticFilterReload, SettingsRows, WebsearchInterception},
};
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    ProxyCallback, ProxyCallbackSource,
};
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex as SyncMutex, PoisonError};
use tokio::sync::Mutex;

#[async_trait]
pub trait SearchReload: Send + Sync {
    async fn reload(&self, kind: SearchKind) -> Result<(), SettingsReloadError>;

    async fn websearch_active(&self) -> bool {
        false
    }
}

pub struct Reloads<Router>
where
    Router: Send + Sync,
{
    pub reloader: Mutex<SettingsReloader>,
    pub rows: Arc<dyn SettingsRows>,
    pub filter: Option<Arc<dyn SemanticFilterReload<Router>>>,
    pub router: Option<Arc<Router>>,
    pub websearch: Arc<dyn WebsearchInterception>,
}
#[async_trait]
impl<Router> SearchReload for Reloads<Router>
where
    Router: Send + Sync,
{
    async fn reload(&self, kind: SearchKind) -> Result<(), SettingsReloadError> {
        let mut reloader = self.reloader.lock().await;
        match kind {
            SearchKind::Semantic => {
                reloader
                    .reload_semantic_filter(
                        self.rows.as_ref(),
                        self.filter.as_deref(),
                        self.router.as_deref(),
                    )
                    .await;
            }
            SearchKind::WebSearch => {
                reloader
                    .reload_websearch(self.rows.as_ref(), self.websearch.as_ref())
                    .await;
            }
            SearchKind::ToolSearch => (),
        }
        drop(reloader);
        Ok(())
    }
}

// Both periodic sync and a local settings write update the same proxy callback.
pub struct LiveWebsearch<T> {
    pub config: Arc<Mutex<ProxyConfigState>>,
    pub callbacks: Arc<T>,
    pub applied: SyncMutex<Option<JsonValue>>,
}

impl<T: WebsearchInterception + ProxyCallbackSource> ProxyCallbackSource for LiveWebsearch<T> {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        if let Ok(config) = self.config.try_lock()
            && let Some(value) = config.litellm_settings.get("websearch_interception_params")
            && let Some(block) = value.as_object()
            && let Some(enabled) = block.get("enabled").and_then(JsonValue::as_bool)
        {
            let mut applied = self.applied.lock().unwrap_or_else(PoisonError::into_inner);
            if applied.as_ref() != Some(value) {
                match enabled.then(|| handler_params(block)).transpose() {
                    Ok(params) => {
                        self.callbacks.apply(params.as_ref());
                        *applied = Some(value.clone());
                    }
                    Err(error) => tracing::warn!(%error, "could not initialize web search"),
                }
            }
        }
        self.callbacks.callbacks()
    }
}

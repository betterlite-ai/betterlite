use super::decode::SearchKind;
use crate::db_settings_reload::{
    SettingsReloadError, SettingsReloader,
    ports::{SemanticFilterReload, SettingsRows, WebsearchInterception},
};
use async_trait::async_trait;
use std::sync::Arc;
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

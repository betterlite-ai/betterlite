#![cfg(any(test, feature = "testing"))]
use crate::routing::fallback_management::configuration::settings_store;
use async_trait::async_trait;
use betterlite_config::loader::{ConfigError as LoadError, ConfigLoader};
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_models::source::CatalogStore;
use betterlite_server_ops::fallback_management::{Repository, Service};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::{sync::watch, task::yield_now};
pub struct Rows {
    pub row: watch::Sender<Option<JsonData>>,
    pub fail: AtomicBool,
}
#[async_trait]
impl Repository for Rows {
    async fn read(&self) -> Result<Option<JsonData>, ConfigError> {
        Ok(self.row.borrow().clone())
    }
    async fn write(&self, data: JsonData) -> Result<(), ConfigError> {
        yield_now().await;
        if self.fail.load(Ordering::SeqCst) {
            return Err(ConfigError::Database(DbError::NoDbConnected));
        }
        drop(self.row.send_replace(Some(data)));
        Ok(())
    }
}

pub struct Fixture {
    pub config: Config,
    pub environment: BTreeMap<String, String>,
    pub rows: Arc<Rows>,
}
impl Fixture {
    pub fn load(
        yaml: &str,
        data: Option<JsonData>,
        lookup: BTreeMap<String, String>,
    ) -> Result<Self, LoadError> {
        let loader = ConfigLoader { lookup };
        let config = loader.load(yaml)?;
        let rows = Arc::new(Rows {
            row: watch::Sender::new(data),
            fail: AtomicBool::new(false),
        });
        Ok(Self {
            config,
            environment: loader.lookup,
            rows,
        })
    }

    #[cfg(test)]
    pub(crate) fn seeded() -> Self {
        let environment = BTreeMap::from([
            ("ROUTER_TIMEOUT".to_owned(), "17.5".to_owned()),
            ("FILTER_TAGS".to_owned(), "false".to_owned()),
            ("EMPTY_TIMEOUT".to_owned(), String::new()),
        ]);
        let data = serde_json::from_str(include_str!("row.json")).unwrap();
        Self::load(include_str!("settings.yaml"), Some(data), environment).unwrap()
    }

    #[must_use]
    pub fn service(&self, models: Option<BTreeSet<String>>) -> Service {
        let settings = settings_store(&self.config, &self.environment);
        let store: Arc<dyn Repository> = Arc::<Rows>::clone(&self.rows);
        Service::new(
            &self.config,
            settings,
            Some(store),
            models,
            Arc::new(CatalogStore::bundled()),
        )
    }
}

#[cfg(test)]
impl Rows {
    pub(crate) fn settings(&self) -> JsonData {
        let mut stored = self.row.borrow().clone().unwrap();
        if let JsonData::Object(fields) = &mut stored {
            let categories = [
                "fallbacks",
                "context_window_fallbacks",
                "content_policy_fallbacks",
            ];
            fields.retain(|name, _| !categories.contains(&name.as_str()));
        }
        stored
    }
}

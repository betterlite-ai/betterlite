#![cfg(any(test, feature = "testing"))]
use crate::routing::fallback_management::configuration::settings_store;
use async_trait::async_trait;
use betterlite_config::loader::{ConfigError as LoadError, ConfigLoader};
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_repository::config::ConfigError;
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
    pub rows: Arc<Rows>,
}
impl Fixture {
    pub fn load(yaml: &str, data: Option<JsonData>) -> Result<Self, LoadError> {
        let lookup = BTreeMap::<String, String>::new();
        let config = ConfigLoader { lookup }.load(yaml)?;
        let rows = Arc::new(Rows {
            row: watch::Sender::new(data),
            fail: AtomicBool::new(false),
        });
        Ok(Self { config, rows })
    }

    #[must_use]
    pub fn service(&self, models: Option<BTreeSet<String>>) -> Service {
        let settings = settings_store(&self.config);
        let store: Arc<dyn Repository> = Arc::<Rows>::clone(&self.rows);
        Service::new(&self.config, settings, Some(store), models)
    }
}

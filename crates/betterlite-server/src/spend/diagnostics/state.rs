use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::database_urls::Settings as DatabaseUrlSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use chrono::{DateTime, Utc};

use super::refresh::{MaterializedViewRefresh, PostgresViewRefresh, RefreshError};
use super::store::{DiagnosticsStore, PostgresDiagnosticsStore};

// the handler's wall clock, so the end-user window's defaults are testable
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

// every dependency the six handlers read, so a test can drive them with fake ports
#[derive(Clone)]
pub struct DiagnosticsState {
    pub store: Option<Arc<dyn DiagnosticsStore>>,
    pub refresh: Option<Arc<dyn MaterializedViewRefresh>>,
    pub clock: Arc<dyn Clock>,
}

// B8662 builds this from the shared store; the refresh connection resolves the URL the CLI wrote
#[must_use]
pub fn production_state(
    store: Option<Arc<PostgresStore>>,
    database_urls: &DatabaseUrlSettings,
    environment: &BTreeMap<String, String>,
    secrets: &SecretLookup,
) -> DiagnosticsState {
    let diagnostics: Option<Arc<dyn DiagnosticsStore>> = store.map(|database| {
        let handle: Arc<dyn DiagnosticsStore> =
            Arc::new(PostgresDiagnosticsStore { store: database });
        handle
    });
    let refresh = diagnostics
        .as_ref()
        .map(|_| -> Arc<dyn MaterializedViewRefresh> {
            Arc::new(ConfiguredRefresh {
                settings: database_urls.clone(),
                environment: environment.clone(),
                secrets: secrets.clone(),
            })
        });
    DiagnosticsState {
        store: diagnostics,
        refresh,
        clock: Arc::new(SystemClock),
    }
}

struct ConfiguredRefresh {
    settings: DatabaseUrlSettings,
    environment: BTreeMap<String, String>,
    secrets: SecretLookup,
}

#[async_trait]
impl MaterializedViewRefresh for ConfiguredRefresh {
    async fn refresh_monthly_global_spend(&self) -> Result<(), RefreshError> {
        let connection =
            PostgresViewRefresh::from_settings(&self.settings, &self.environment, &self.secrets)
                .await
                .ok_or(RefreshError::Unavailable)?;
        connection.refresh_monthly_global_spend().await
    }
}

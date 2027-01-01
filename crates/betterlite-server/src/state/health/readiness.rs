use std::sync::Arc;

use crate::health_readiness::callback_listing::{CallbackNameSource, CallbackNames};
use crate::health_readiness::db_readiness::{DatabaseProbe, DbReadiness, StallTracker};
use crate::health_readiness::readiness_details::{
    CacheReport, ReadinessSourceError, ReadinessSources,
};
use crate::health_readiness::readiness_routes::{ReadinessPorts, ReadinessState};
use crate::health_readiness::shutdown_state::InFlightCounter;
use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::database_faults::reconnect::DbReconnect as _;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::worker_heartbeat::{PostgresDatabase, count_live_proxy_workers};

use crate::admission_control::AdmissionControl;
use crate::health_readiness::readiness_routes;
use crate::state::shared::Shared;

pub(super) fn routes(config: &Config, shared: &Shared) -> axum::Router {
    let probe: Arc<dyn DatabaseProbe> = Arc::new(Database::from(shared));
    let stall: Arc<dyn StallTracker> = Arc::new(NoStall);
    let readiness_config = &config.sections.health_readiness;
    let db = Arc::new(DbReadiness::new(
        probe,
        stall,
        config.sections.database_availability.allow_requests.clone(),
        readiness_config.db_lookup_stall_window_seconds,
        readiness_config.disable_no_redis_warning,
    ));
    let callbacks = Arc::new(Callbacks {
        names: config.sections.callback_settings.success_callback.clone(),
    });
    let sources: Arc<dyn ReadinessSources> = Arc::new(Sources {
        callbacks: config.sections.callback_settings.success_callback.clone(),
        response_cache: Arc::clone(&shared.response_cache),
        redis_configured: shared.redis.usage.is_some(),
    });
    let admission = Arc::new(AdmissionControl::from_settings(
        &config.sections.admission_control,
        Arc::clone(&shared.prometheus_registry),
    ));
    let in_flight: Arc<dyn InFlightCounter> = Arc::clone(&shared.in_flight);
    let ports = ReadinessPorts {
        in_flight,
        admission,
        db,
        sources,
        callbacks,
    };
    let mut state = ReadinessState::new(
        ports,
        readiness_config.clone(),
        config.sections.env_credential_login.clone(),
        config.sections.aiohttp_transport_toggle.clone(),
    );
    state.shutdown = Arc::clone(&shared.shutdown);
    readiness_routes(state)
}

pub(super) struct Database {
    store: Option<Arc<PostgresStore>>,
    reconnect: Option<Arc<ServingReconnect>>,
}

impl From<&Shared> for Database {
    fn from(shared: &Shared) -> Self {
        Self {
            store: shared.db.as_ref().map(Arc::clone),
            reconnect: shared.db_reconnect.as_ref().map(Arc::clone),
        }
    }
}

#[async_trait]
impl DatabaseProbe for Database {
    fn configured(&self) -> bool {
        self.store
            .as_ref()
            .is_some_and(|store| store.pool.is_some())
    }

    async fn health_check(&self) -> Result<(), DbError> {
        let Some(store) = &self.store else {
            return Err(db_error(ErrorType::NoDbConnection, "No DB Connected"));
        };
        let client = store
            .session()
            .await
            .map_err(|error| db_error(ErrorType::Connect, &error.to_string()))?;
        client
            .simple_query("SELECT 1")
            .await
            .map_err(|error| db_error(ErrorType::Other, &error.to_string()))?;
        Ok(())
    }

    async fn attempt_reconnect(
        &self,
        reason: &str,
        timeout_seconds: f64,
        lock_timeout_seconds: f64,
    ) -> Result<bool, DbError> {
        let Some(mut reconnect) = self.reconnect.as_ref().map(Arc::clone) else {
            return Ok(false);
        };
        reconnect
            .attempt_db_reconnect(reason, timeout_seconds, lock_timeout_seconds)
            .await
    }

    async fn live_worker_count(&self) -> Option<u32> {
        let client = self.store.as_ref()?.session().await.ok()?;
        let database = PostgresDatabase { client };
        count_live_proxy_workers(WriterPinnedClient::Writer(&database))
            .await
            .and_then(|count| u32::try_from(count).ok())
    }
}

fn db_error(error_type: ErrorType, message: &str) -> DbError {
    DbError {
        error_type,
        message: message.to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    }
}

struct NoStall;

impl StallTracker for NoStall {
    fn stalled_within_window(&self, _window_seconds: f64) -> bool {
        false
    }
}

struct Callbacks {
    names: Vec<String>,
}

impl CallbackNameSource for Callbacks {
    fn callback_names(&self) -> CallbackNames {
        let mut names = CallbackNames::default();
        names.success = self.names.clone();
        names
    }
}

struct Sources {
    callbacks: Vec<String>,
    response_cache: Arc<crate::shared_ports::cache::ResponseCacheSlot>,
    redis_configured: bool,
}

#[async_trait]
impl ReadinessSources for Sources {
    fn success_callback_names(&self) -> Vec<String> {
        self.callbacks.clone()
    }

    async fn cache_report(&self) -> Result<Option<CacheReport>, ReadinessSourceError> {
        Ok(self
            .response_cache
            .get()
            .map(|cache| CacheReport::Plain(cache_type(&cache.cache_type).to_owned())))
    }

    fn redis_configured(&self) -> bool {
        self.redis_configured
    }

    fn sso_provider_ready(&self) -> bool {
        false
    }

    fn log_level(&self) -> String {
        tracing::level_filters::LevelFilter::current().to_string()
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_owned()
    }
}

fn cache_type(cache: &betterlite_cache::types::cache_type::LiteLlmCacheType) -> &'static str {
    use betterlite_cache::types::cache_type::LiteLlmCacheType as CacheType;
    match cache {
        CacheType::Local => "local",
        CacheType::Redis => "redis",
        CacheType::RedisSemantic => "redis-semantic",
        CacheType::ValkeySemantic => "valkey-semantic",
        CacheType::S3 => "s3",
        CacheType::Disk => "disk",
        CacheType::QdrantSemantic => "qdrant-semantic",
        CacheType::AzureBlob => "azure-blob",
        CacheType::Gcs => "gcs",
    }
}

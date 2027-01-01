use std::sync::{Arc, PoisonError, RwLock};

use crate::health_readiness::callback_listing::{
    CallbackEntry, CallbackNameSource, CallbackNames, callback_name,
};
use crate::health_readiness::db_readiness::{DatabaseProbe, DbReadiness, StallTracker};
use crate::health_readiness::readiness_details::{
    CacheReport, ReadinessSourceError, ReadinessSources,
};
use crate::health_readiness::readiness_routes::{ReadinessPorts, ReadinessState};
use async_trait::async_trait;
use betterlite_auth::auth_context_sources::sso::{
    SsoConfiguration, SsoRuntime, is_provider_configured,
};
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::database_faults::reconnect::DbReconnect as _;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::database_refresh::native::{DatabaseFailureRef, NativePoolError};
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::worker_heartbeat::{PostgresDatabase, count_live_proxy_workers};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_prompts::arguments::json::Json;

use crate::admission_control::AdmissionControl;
use crate::admission_control::in_flight::InFlightRequests;
use crate::health_readiness::readiness_routes;
use crate::shared_ports::cache::ResponseCacheSlot;
use crate::state::ServerState;
use crate::state::shared::Shared;

pub(super) fn routes(server: &ServerState) -> axum::Router {
    let config = &server.config;
    let shared = server.shared.as_ref();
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
    let callbacks = Arc::new(Callbacks(Arc::clone(&shared.callbacks)));
    let router_has_redis = server
        .token_limits
        .as_ref()
        .is_some_and(|runtime| runtime.io.remote.is_some());
    let sources: Arc<dyn ReadinessSources> = Arc::new(Sources {
        callbacks: Arc::clone(&callbacks),
        response_cache: Arc::clone(&shared.response_cache),
        redis_configured: shared.redis.usage.is_some() || router_has_redis,
        sso: Arc::clone(&server.auth_context_sources.sso),
    });
    let admission = Arc::new(AdmissionControl::from_settings(
        &config.sections.admission_control,
        Arc::clone(&shared.prometheus_registry),
    ));
    let ports = ReadinessPorts {
        in_flight: Arc::<InFlightRequests>::clone(&shared.in_flight),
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
        let client = store.session().await.map_err(|error| {
            let transport = DatabaseFailureRef::Session(&error).is_transport_error();
            db_error(transport_error(transport), &error.to_string())
        })?;
        client.simple_query("SELECT 1").await.map_err(|source| {
            let message = source.to_string();
            let transport = NativePoolError::Query { source }.is_connection_failure();
            db_error(transport_error(transport), &message)
        })?;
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

const fn transport_error(transport: bool) -> ErrorType {
    if transport {
        ErrorType::Connect
    } else {
        ErrorType::Other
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

struct Callbacks(Arc<RwLock<CallbackRegistry>>);

impl CallbackNameSource for Callbacks {
    fn callback_names(&self) -> CallbackNames {
        let registry = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let names = |list| {
            registry
                .list_identities(list)
                .iter()
                .cloned()
                .map(CallbackEntry::Registered)
                .map(|entry| callback_name(&entry))
                .collect()
        };
        CallbackNames {
            callbacks: names(CallbackList::Callbacks),
            input: names(CallbackList::Input),
            failure: names(CallbackList::Failure),
            success: names(CallbackList::Success),
            async_success: Vec::new(),
            async_failure: Vec::new(),
            async_input: Vec::new(),
        }
    }
}

struct Sources {
    callbacks: Arc<Callbacks>,
    response_cache: Arc<ResponseCacheSlot>,
    redis_configured: bool,
    sso: Arc<SsoConfiguration>,
}

#[async_trait]
impl ReadinessSources for Sources {
    fn success_callback_names(&self) -> Vec<String> {
        self.callbacks.callback_names().success
    }

    async fn cache_report(&self) -> Result<Option<CacheReport>, ReadinessSourceError> {
        let Some((cache, semantic)) = self.response_cache.snapshot() else {
            return Ok(None);
        };
        let cache_type = cache_type(&cache.cache_type).to_owned();
        if let Some(backend) = semantic
            && let Some(info) = backend.index_info().await
        {
            let index_info = info.unwrap_or_else(|error| {
                Json::Text(format!("index does not exist - error: {error}"))
            });
            return Ok(Some(CacheReport::Semantic {
                cache_type,
                index_info,
            }));
        }
        Ok(Some(CacheReport::Plain(cache_type)))
    }

    fn redis_configured(&self) -> bool {
        self.redis_configured
    }

    fn sso_provider_ready(&self) -> bool {
        is_provider_configured(
            &self.sso,
            SsoRuntime {
                saml_available: cfg!(feature = "saml"),
            },
        )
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

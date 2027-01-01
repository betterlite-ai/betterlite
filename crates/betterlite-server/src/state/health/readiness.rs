use std::sync::{Arc, PoisonError, RwLock};

use crate::health_readiness::callback_listing::{
    CallbackEntry, CallbackNameSource, CallbackNames, callback_name,
};
use crate::health_readiness::db_readiness::DbReadiness;
use crate::health_readiness::readiness_details::{
    CacheReport, ReadinessSourceError, ReadinessSources,
};
use crate::health_readiness::readiness_routes::ReadinessState;
use async_trait::async_trait;
use betterlite_auth::auth_context_sources::sso::{
    SsoConfiguration, SsoRuntime, is_provider_configured,
};
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_prometheus::collector_factory::collector::MetricValue;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_prometheus::collector_registry::metric::sample::Sample;
use betterlite_prompts::arguments::json::Json;
use rust_decimal::prelude::ToPrimitive as _;
use tracing::{Level, enabled};

use crate::admission_control::in_flight::InFlightRequests;
use crate::health_readiness::readiness_routes::{self, AdmissionCounter, AdmissionCounters};
use crate::proxy_router::handle::RouterHandle;
use crate::shared_ports::cache::ResponseCacheSlot;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use crate::state::central_auth_checks::build::tracker;

use self::database::Database;

pub(super) mod database;
mod tests;

pub(super) fn routes(server: &ServerState) -> axum::Router {
    let config = &server.config;
    let shared = server.shared.as_ref();
    let readiness_config = &config.sections.health_readiness;
    let db = Arc::new(DbReadiness::new(
        Arc::new(Database::from(shared)),
        Slot::composed(&server.auth_key_lookup)
            .map_or_else(|| Arc::new(tracker()), |keys| Arc::clone(&keys.tracker)),
        config.sections.database_availability.allow_requests.clone(),
        readiness_config.db_lookup_stall_window_seconds,
        readiness_config.disable_no_redis_warning,
    ));
    let callbacks = Arc::new(Callbacks(Arc::clone(&shared.callbacks)));
    let sources = Sources {
        callbacks: Arc::clone(&callbacks),
        response_cache: Arc::clone(&shared.response_cache),
        redis_configured: shared.redis.usage.is_some(),
        router: Arc::clone(&shared.router),
        sso: Arc::clone(&server.auth_context_sources.sso),
    };
    readiness_routes(ReadinessState {
        shutdown: Arc::clone(&shared.shutdown),
        in_flight: Arc::<InFlightRequests>::clone(&shared.in_flight),
        admission: Arc::new(AdmissionMetrics(Arc::clone(&shared.prometheus_registry))),
        db,
        sources: Arc::new(sources),
        callbacks,
        settings: readiness_config.clone(),
        env_credential_login: config.sections.env_credential_login.clone(),
        aiohttp_transport: config.sections.aiohttp_transport_toggle.clone(),
    })
}

struct AdmissionMetrics(Arc<CollectorRegistry>);

impl AdmissionCounter for AdmissionMetrics {
    fn counters(&self) -> AdmissionCounters {
        let value = |name| {
            self.0
                .get(name)
                .and_then(|metric| metric.series(&[]))
                .map_or(0, sample_count)
        };
        let rejected = self
            .0
            .get("litellm_admission_rejected_requests_total")
            .into_iter()
            .flat_map(|metric| metric.series_in_use_order())
            .map(|(_labels, sample)| sample_count(sample))
            .fold(0_u64, u64::saturating_add);
        AdmissionCounters {
            admitted: value("litellm_admission_admitted_requests"),
            queued: value("litellm_admission_queued_requests"),
            rejected,
        }
    }
}

fn sample_count(sample: Sample) -> u64 {
    let MetricValue::Finite(number) = sample.total else {
        return 0;
    };
    number.to_u64().unwrap_or_default()
}

pub(super) struct Callbacks(pub(super) Arc<RwLock<CallbackRegistry>>);

impl CallbackNameSource for Callbacks {
    fn callback_names(&self) -> CallbackNames {
        let registry = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let names = |list| {
            registry
                .list_identities(list)
                .iter()
                .cloned()
                .map(|identity| callback_name(&CallbackEntry::Registered(identity)))
                .collect()
        };
        CallbackNames {
            callbacks: names(CallbackList::Callbacks),
            input: names(CallbackList::Input),
            failure: names(CallbackList::Failure),
            success: names(CallbackList::Success),
            async_success: names(CallbackList::Success),
            async_failure: names(CallbackList::Failure),
            async_input: names(CallbackList::Input),
        }
    }
}

struct Sources {
    callbacks: Arc<Callbacks>,
    response_cache: Arc<ResponseCacheSlot>,
    redis_configured: bool,
    router: Arc<RouterHandle>,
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
        let cache_type: String =
            transcode(&cache.cache_type).map_err(|error| ReadinessSourceError::Unavailable {
                message: error.to_string(),
            })?;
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
            || self
                .router
                .get()
                .is_some_and(|router| router.redis_cache().is_some())
            || self.response_cache.get().is_some_and(|cache| {
                matches!(
                    cache.cache_type,
                    LiteLlmCacheType::Redis
                        | LiteLlmCacheType::RedisSemantic
                        | LiteLlmCacheType::ValkeySemantic
                )
            })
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
        match () {
            () if enabled!(Level::DEBUG) => "DEBUG",
            () if enabled!(Level::INFO) => "INFO",
            () if enabled!(Level::WARN) => "WARNING",
            () if enabled!(Level::ERROR) => "ERROR",
            () => "NOTSET",
        }
        .to_owned()
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_owned()
    }
}

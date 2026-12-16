pub mod general_settings;
mod tests;

use super::ServerState;
use betterlite_logging::logging_success::ports::StreamAssembler;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_connection_settings::environment::EnvironmentLookup;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_router::redis_failure_policy::Settings as FailureSettings;
use betterlite_server_ops::redis_cache_wiring::build::{
    RedisCacheRequest, RedisCacheWiring, RedisCacheWiringError,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;
use std::time::Instant;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_server_management::python_hooks::PythonHooks;

use crate::admission_control::in_flight::InFlightRequests;
use crate::health_readiness::shutdown_state::ShutdownState;

pub struct Shared {
    pub bundled_catalog: Arc<ModelCatalog>,
    pub client: ProxiedClient,
    pub http: ProxiedClient,
    pub aws_credentials: AwsCredentialChain,
    pub environment: BTreeMap<String, String>,
    pub python_hooks: Arc<PythonHooks>,
    pub stream_assembler: Arc<dyn StreamAssembler>,
    pub prometheus_registry: Arc<CollectorRegistry>,
    pub in_flight: Arc<InFlightRequests>,
    pub shutdown: Arc<ShutdownState>,
}

pub(crate) struct CacheEvents(pub(crate) &'static str);

impl ServiceHooks for CacheEvents {
    fn success(&self, _event: &ServiceEvent) {}
    fn failure(&self, event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {
        tracing::warn!(operation = event.call_type, "{}", self.0);
    }
}

pub(crate) async fn connect_redis<E>(
    state: &ServerState,
    events: CacheEvents,
    request: RedisCacheRequest,
    environment: &E,
) -> Result<Arc<RedisCache>, RedisCacheWiringError>
where
    E: EnvironmentLookup + Sync,
{
    let started = Instant::now();
    let wiring = RedisCacheWiring {
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(events),
        policy: FailureSettings::from(&state.config.sections.redis_failure_policy),
        clock: Arc::new(move || started.elapsed()),
        default_ttl: 60,
        default_major_version: 7,
    };
    wiring.build(request, environment).await.map(Arc::new)
}

use crate::state::{
    ServerState,
    shared::redis::{CacheEvents, connect_redis},
};
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::{
    scalars::{BoolOrText, FloatOrText, IntOrText},
    settings::{ClientKind, RedisOverrides},
};
use betterlite_redis::redis_connection_settings::resolve::resolve_redis_kwargs;
use betterlite_redis::redis_connection_settings::secret_reads::read_through_manager;
use betterlite_router::budget_increment::redis_cache_window::RedisCacheWindow;
use betterlite_router::routing_state_store::RedisSettings;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheRequest;

pub(super) async fn connect(state: &ServerState) -> Option<RedisCacheWindow> {
    let settings = RedisSettings::try_from(&state.config.sections.routing_state_store).ok()?;
    let connection = settings.connection;
    let mut overrides = RedisOverrides::default();
    overrides.host.clone_from(&settings.host);
    overrides.url = settings.url.map(Some);
    overrides.password = settings.password.map(Some);
    overrides.port = settings.port.map(IntOrText::Value);
    overrides.db = connection.db.map(IntOrText::Value);
    overrides.ssl = connection.ssl.map(BoolOrText::Value);
    overrides.username = connection.username;
    overrides.socket_timeout = Some(FloatOrText::Value(settings.socket_timeout));
    overrides.socket_connect_timeout = connection.socket_connect_timeout.map(FloatOrText::Value);
    overrides.socket_keepalive = connection.socket_keepalive.map(BoolOrText::Value);
    overrides.max_connections = connection.max_connections.map(IntOrText::Value);
    overrides.health_check_interval = connection.health_check_interval.map(IntOrText::Value);
    let request = RedisCacheRequest {
        overrides,
        namespace: settings.namespace,
        family: RedisCacheFamily::Standalone,
        redis_flush_size: None,
    };
    // the Router builds this Redis through get_secret, so its REDIS_* names come from the manager
    let (environment, _replayed) = read_through_manager(&state.shared.live_secrets, |probe| {
        resolve_redis_kwargs(request.overrides.clone(), ClientKind::Async, probe)
    })
    .await
    .inspect_err(|_error| tracing::warn!("shared budget cache unavailable"))
    .ok()?;
    let events = CacheEvents("routing budget Redis operation failed");
    let cache = connect_redis(state, events, request, &environment)
        .await
        .inspect_err(|_error| tracing::warn!("shared budget cache unavailable"))
        .ok()?;
    Some(RedisCacheWindow { cache })
}

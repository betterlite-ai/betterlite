use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_server_management::model_deprecation::clock::SystemClock;

use crate::health_shared::cache::RedisHealthCache;
use crate::health_shared::manager::SharedHealthCheckManager;
use crate::health_shared::route::{SharedHealthSwitch, SharedStatusState, shared_status_router};
use crate::health_shared::settings::SharedHealthSettings;
use crate::health_shared::status_view::SharedHealthStatusSource;
use crate::state::shared::Shared;

pub(super) fn router(config: &Config, shared: &Shared) -> axum::Router {
    let settings = &config.sections.health_check_settings;
    let checks = if settings.use_shared_health_check {
        SharedHealthSwitch::Enabled
    } else {
        SharedHealthSwitch::Disabled
    };
    let status = shared.redis.usage.as_ref().and_then(|redis| {
        let ttl = SharedHealthSettings::resolve(&shared.environment)
            .inspect_err(|error| tracing::error!(%error, "shared health settings are invalid"))
            .ok()?;
        let cache = Arc::new(RedisHealthCache {
            cache: Arc::clone(redis),
        });
        let manager: Arc<dyn SharedHealthStatusSource> = Arc::new(SharedHealthCheckManager::new(
            Some(cache),
            ttl,
            Arc::new(SystemClock),
            shared.http.tracker.clone(),
        ));
        Some(manager)
    });
    shared_status_router(SharedStatusState { checks, status })
}

use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_server_management::model_deprecation::clock::SystemClock;

use crate::health_shared::cache::{RedisHealthCache, SharedHealthCache};
use crate::health_shared::manager::SharedHealthCheckManager;
use crate::health_shared::route::{SharedHealthSwitch, SharedStatusState, shared_status_router};
use crate::health_shared::settings::SharedHealthSettings;
use crate::health_shared::status_view::SharedHealthStatusSource;
use crate::state::shared::Shared;

pub(super) fn router(config: &Config, shared: &Shared) -> axum::Router {
    let checks = if config
        .sections
        .health_check_settings
        .use_shared_health_check
    {
        SharedHealthSwitch::Enabled
    } else {
        SharedHealthSwitch::Disabled
    };
    let status = shared.redis.usage.as_ref().and_then(|cache| {
        let settings = SharedHealthSettings::resolve(&shared.environment)
            .inspect_err(|error| tracing::error!(%error, "shared health settings are invalid"))
            .ok()?;
        let redis: Arc<dyn SharedHealthCache> = Arc::new(RedisHealthCache {
            cache: Arc::clone(cache),
        });
        let manager: Arc<dyn SharedHealthStatusSource> = Arc::new(SharedHealthCheckManager::new(
            Some(redis),
            settings,
            Arc::new(SystemClock),
            shared.http.tracker.clone(),
        ));
        Some(manager)
    });
    shared_status_router(SharedStatusState { checks, status })
}

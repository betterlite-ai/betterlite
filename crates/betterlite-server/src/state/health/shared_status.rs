use std::sync::Arc;

use crate::health_shared::error::SharedHealthSettingsError;
use betterlite_config::types::Config;
use betterlite_env::EnvError;
use betterlite_server_management::model_deprecation::clock::SystemClock;

use crate::health_shared::cache::RedisHealthCache;
use crate::health_shared::manager::SharedHealthCheckManager;
use crate::health_shared::route::{SharedHealthSwitch, SharedStatusState, shared_status_router};
use crate::health_shared::settings::SharedHealthSettings;
use crate::health_shared::status_view::SharedHealthStatusSource;
use crate::state::shared::Shared;

pub(super) fn router(config: &Config, shared: &Shared) -> Result<axum::Router, EnvError> {
    let ttl = SharedHealthSettings::resolve(&shared.environment)
        .map_err(|SharedHealthSettingsError::Environment(source)| source)?;
    let settings = &config.sections.health_check_settings;
    let checks = if settings.use_shared_health_check {
        SharedHealthSwitch::Enabled
    } else {
        SharedHealthSwitch::Disabled
    };
    let status = shared
        .redis
        .usage
        .as_ref()
        .map(|redis| -> Arc<dyn SharedHealthStatusSource> {
            let cache = Arc::new(RedisHealthCache {
                cache: Arc::clone(redis),
            });
            Arc::new(SharedHealthCheckManager::new(
                Some(cache),
                ttl,
                Arc::new(SystemClock),
                shared.http.tracker.clone(),
            ))
        });
    Ok(shared_status_router(SharedStatusState { checks, status }))
}

use crate::health_shared::route::{SharedHealthSwitch, SharedStatusState, shared_status_router};
use betterlite_config::types::Config;

pub(super) fn router(config: &Config) -> axum::Router {
    let checks = if config
        .sections
        .health_check_settings
        .use_shared_health_check
    {
        SharedHealthSwitch::Enabled
    } else {
        SharedHealthSwitch::Disabled
    };
    shared_status_router(SharedStatusState {
        checks,
        status: None,
    })
}

use crate::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_management::{
    allowed_ip_routes::overlay as ips, model_info_v2::overlay as model_info,
    sso_settings_routes::state as sso, ui_theme_routes::ports as theme,
};
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_spend::cost_settings_routes::port as cost;

// The bundle ports predate composition and expose different error enums for the same reload failures.
pub(crate) trait ReloadError: Sized {
    const DATABASE: Self;
    const RELOAD: Self;
    const PASS_THROUGH: Self;
}

impl ReloadError for sso::ConfigOverlayPortError {
    const DATABASE: Self = Self::DatabaseUnavailable;
    const RELOAD: Self = Self::Reload;
    const PASS_THROUGH: Self = Self::PassThrough;
}

impl ReloadError for theme::ConfigOverlayPortError {
    const DATABASE: Self = Self::DatabaseUnavailable;
    const RELOAD: Self = Self::Reload;
    const PASS_THROUGH: Self = Self::PassThrough;
}

impl ReloadError for ips::ConfigOverlayPortError {
    const DATABASE: Self = Self::DatabaseUnavailable;
    const RELOAD: Self = Self::Reload;
    const PASS_THROUGH: Self = Self::PassThrough;
}

impl ReloadError for model_info::ConfigOverlayPortError {
    const DATABASE: Self = Self::DatabaseUnavailable;
    const RELOAD: Self = Self::Reload;
    const PASS_THROUGH: Self = Self::PassThrough;
}

impl ReloadError for cost::ConfigOverlayPortError {
    const DATABASE: Self = Self::DatabaseUnavailable;
    const RELOAD: Self = Self::Reload;
    const PASS_THROUGH: Self = Self::Reload;
}

pub(crate) async fn reload<Failure>(
    port: &dyn ConfigOverlayPort,
) -> Result<ConfigWithBaseline, Failure>
where
    Failure: ReloadError,
{
    port.reload_config().await.map_err(|error| match error {
        ConfigOverlayPortError::DatabaseUnavailable => Failure::DATABASE,
        ConfigOverlayPortError::Reload => Failure::RELOAD,
        ConfigOverlayPortError::PassThrough => Failure::PASS_THROUGH,
    })
}

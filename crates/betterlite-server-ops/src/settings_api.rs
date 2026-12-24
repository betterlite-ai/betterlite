use self::overlay::{CostOverlay, IpOverlay, ReloadOverlay};
use crate::{
    callback_metadata_routes,
    config_overlay_port::ConfigOverlayPort,
    coordination_redis_routes::{route as redis_routes, state::CoordinationRedisRoutesState},
    cyberark_config_routes::{self, state::CyberArkState},
    search_settings_routes::{routes as search_routes, state::SearchState},
    signup_defaults_routes::{routes as signup_routes, state::SignupState},
    vault_config_routes::{self, state::VaultState},
};
use axum::Router;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_server_management::{
    allowed_ip_routes::{self, state::AllowedIpState},
    sso_settings_routes::{self, state::SsoSettingsState},
    ui_settings_routes::{routes as ui_routes, state::UiSettingsRoutesState},
    ui_theme_routes::{self, UiThemeState},
    user_banner_routes::{self, BannerState},
};
use betterlite_server_spend::cost_settings_routes::{
    port::ConfigOverlayPort as CostPort, routes as cost_routes,
};
use std::sync::Arc;
use tokio::sync::RwLock;

pub(crate) mod audit_header;
mod fixtures;
pub mod live_effects;
pub mod overlay;
pub(crate) mod override_environment;
mod tests;

// These three bundles depend on ServerState in the parent crate; B8675 supplies them without a reverse dependency.
pub struct ParentRoutes {
    pub estimates: Router,
    pub compliance: Router,
    pub releases: Router,
}

pub struct SettingsState {
    pub prompt_cache: Router,
    pub parent: ParentRoutes,
    pub cost: Arc<dyn CostPort>,
    pub coordination: CoordinationRedisRoutesState,
    pub signup: SignupState,
    pub search: SearchState,
    pub allowed_ips: AllowedIpState,
    pub ui: UiSettingsRoutesState,
    pub sso: SsoSettingsState,
    pub theme: UiThemeState,
    pub callbacks: Arc<RwLock<CallbackRegistry>>,
    pub banner: BannerState,
    pub vault: VaultState,
    pub cyberark: CyberArkState,
}

pub struct SettingsRouters {
    pub keyed: Router,
    pub public: Router,
}

pub fn routes(mut state: SettingsState, overlay: Arc<dyn ConfigOverlayPort>) -> SettingsRouters {
    state.search.callbacks = Arc::clone(&state.callbacks);
    let cost = Arc::new(CostOverlay {
        reload: Arc::clone(&overlay),
        effects: state.cost,
    });
    state.allowed_ips.overlay = Arc::new(IpOverlay {
        reload: Arc::clone(&overlay),
        effects: state.allowed_ips.overlay,
    });
    let sso = Arc::new(ReloadOverlay(Arc::clone(&overlay)));
    // B1660 returns both paths together; exact service mounts preserve its public GET boundary.
    let ui = ui_routes::routes(state.ui).into_service();
    let theme = ui_theme_routes::routes(state.theme, Arc::new(ReloadOverlay(Arc::clone(&overlay))));
    let keyed = Router::new()
        .merge(cost_routes::router(cost))
        .merge(state.prompt_cache)
        .merge(state.parent.estimates)
        .merge(redis_routes::router(state.coordination))
        .merge(state.parent.compliance)
        .merge(state.parent.releases)
        .merge(search_routes::router(state.search, Arc::clone(&overlay)))
        .merge(signup_routes::router(state.signup, overlay))
        .merge(allowed_ip_routes::routes(state.allowed_ips))
        .route_service(ui_routes::UPDATE_UI_SETTINGS_PATH, ui.clone())
        .merge(sso_settings_routes::routes(state.sso, sso))
        .merge(theme.keyed)
        .merge(callback_metadata_routes::router(state.callbacks))
        .merge(user_banner_routes::router(state.banner))
        .merge(vault_config_routes::router(state.vault))
        .merge(cyberark_config_routes::router(state.cyberark));
    SettingsRouters {
        keyed,
        public: theme
            .public
            .route_service(ui_routes::GET_UI_SETTINGS_PATH, ui),
    }
}

pub(crate) mod database;
mod tests;

use std::env::current_exe;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use betterlite_config::types::Config;
use betterlite_config::ui_theme::load_ui_theme_settings;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_management::onboarding_routes::assets::Assets;
use betterlite_server_management::onboarding_routes::{self, Onboarding};
use betterlite_server_management::password_policy::breach::{
    BreachChecker, HIBP_RANGE_API_BASE, HIBP_TIMEOUT,
};
use betterlite_server_management::password_policy::hashing::{OsSalts, PasswordHasher};
use chrono::Utc;

use self::database::Database;
use crate::app::edge::ui::assets::Paths;
use crate::state::ServerState;
use crate::state::shared::Shared;

pub(crate) fn breach_checker(config: &Config, shared: &Shared) -> BreachChecker {
    BreachChecker {
        client: shared.http.clone(),
        base: HIBP_RANGE_API_BASE.to_owned(),
        timeout: HIBP_TIMEOUT,
        enabled: config.sections.password_policy.check_breached_passwords,
    }
}

fn onboarding(state: &Arc<ServerState>) -> Onboarding<Database, BreachChecker> {
    let config = &state.config;
    let shared = &state.shared;
    let database = shared
        .db
        .as_ref()
        .map(|store| Database::build(state, store));
    Onboarding {
        database: database.map(Arc::new),
        master_key: config.general_settings.master_key.clone(),
        sections: Arc::from(config.sections.clone()),
        premium_user: shared.proxy_logging.premium_user(),
        urls: CustomUrls {
            proxy_base_url: config.sections.proxy_base_url.proxy_base_url.clone(),
        },
        clock: Utc::now,
        breach: Arc::new(breach_checker(config, shared)),
        // Bound scrypt memory to four concurrent hashes as on the password change route.
        hashing: PasswordHasher::new(OsSalts, 4),
    }
}

fn assets(state: &ServerState, executable: &Path) -> Assets {
    let settings = &state.config.sections.dashboard_assets;
    let paths = Paths::resolve(settings, executable);
    let environment = &state.shared.environment;
    // The public endpoints use the environment half of the theme, independent of stored UI settings.
    let theme = load_ui_theme_settings("{}", environment)
        .inspect_err(|error| tracing::error!(%error, "cannot load dashboard branding"))
        .unwrap_or_default();
    Assets {
        theme: theme.environment,
        home: environment.get("HOME").map(PathBuf::from),
        directory: Some(paths.runtime_assets),
        non_root: settings.non_root,
        bundled: paths.packaged_assets,
        dashboard: paths.packaged_ui,
    }
}

pub(super) fn routes(state: &Arc<ServerState>) -> Router {
    let executable = current_exe().unwrap_or_else(|error| {
        tracing::error!(%error, "cannot locate packaged dashboard assets");
        // Never look for public files in the process working directory.
        PathBuf::from("/proc/self/exe")
    });
    onboarding_routes::routes(onboarding(state), assets(state, &executable))
}

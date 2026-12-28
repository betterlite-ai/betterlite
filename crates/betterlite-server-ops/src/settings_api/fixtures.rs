#![cfg(test)]

pub(super) mod ports;
mod redis;
use self::ports::Ports;
use crate::prompt_cache_routes::fixtures::{Mode, routes as prompt_cache_routes};

use super::{ParentRoutes, SettingsState};
use crate::cyberark_config_routes::tests::fixtures::Fixture as CyberArkFixture;
use crate::search_settings_routes::state::SearchState;
use crate::vault_config_routes::tests::fixtures::Fixture as VaultFixture;
use crate::{
    coordination_redis_routes::state::CoordinationRedisRoutesState,
    signup_defaults_routes::testing::{Fixture, support::state},
};
use axum::{
    Router,
    routing::{get, post},
};
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, OsNonces, diagnostics::TracingDiagnostics,
};
use betterlite_server_management::{
    allowed_ip_routes::state::AllowedIpState,
    config_override_support::environment::RuntimeEnvironment,
    sso_settings_routes::state::{SharedRuntimeEnvironment, SsoSettingsState},
    ui_settings_routes::{config::SharedSettingsStore, state::UiSettingsRoutesState},
    ui_theme_routes::UiThemeState,
    user_banner_routes::BannerState,
};
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

pub(super) fn settings(fake: &Arc<Fixture>) -> SettingsState {
    let (ports, signup) = (Arc::new(Ports::default()), state(fake, false));
    let (ui, theme, banner) = management(&ports);
    let (allowed_ips, sso) = access(&ports);
    SettingsState {
        prompt_cache: prompt_cache_routes(Mode::Ready),
        parent: parent_routes(),
        cost: Arc::<Ports>::clone(&ports),
        coordination: coordination(&ports),
        search: SearchState {
            config: Arc::clone(&signup.config),
            database: signup.database.clone(),
            runtime: Arc::clone(&signup.runtime),
            audit: Arc::clone(&signup.audit),
            callbacks: Arc::new(RwLock::new(CallbackRegistry::new(10))),
            reinitialize: Arc::<Ports>::clone(&ports),
        },
        signup,
        allowed_ips,
        ui,
        sso,
        theme,
        callbacks: Arc::new(RwLock::new(CallbackRegistry::new(10))),
        banner,
        vault: VaultFixture::new().state,
        cyberark: CyberArkFixture::new().state,
    }
}

fn coordination(ports: &Arc<Ports>) -> CoordinationRedisRoutesState {
    let probe = redis::OfflineProbe(LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::default(),
    });
    CoordinationRedisRoutesState {
        settings: Arc::<Ports>::clone(ports),
        database: None,
        invalidation: Arc::<Ports>::clone(ports),
        audit: Arc::<Ports>::clone(ports),
        config: Arc::new(ProxyConfigState::new(PathBuf::from("unused"), false)),
        cache_is_redis: false,
        #[cfg(not(feature = "testing"))]
        secrets: probe.0.clone(),
        #[cfg(feature = "testing")]
        environment: Arc::default(),
        probe: Arc::new(probe),
    }
}

fn parent_routes() -> ParentRoutes {
    ParentRoutes {
        estimates: Router::new().route("/cost/estimate", post(|| async { "estimates" })),
        compliance: Router::new()
            .route("/compliance/gdpr", post(|| async { "compliance" }))
            .route("/compliance/eu-ai-act", post(|| async { "compliance" })),
        releases: Router::new().route("/get/latest_release_info", get(|| async { "releases" })),
    }
}

fn management(ports: &Arc<Ports>) -> (UiSettingsRoutesState, UiThemeState, BannerState) {
    let ui = UiSettingsRoutesState {
        store: Some(Arc::<Ports>::clone(ports)),
        config: Arc::new(SharedSettingsStore::new(
            SettingsStore::from(Section::GeneralSettings),
            false,
        )),
        cache: Arc::<Ports>::clone(ports),
        audit: Arc::<Ports>::clone(ports),
        ptu: Arc::<Ports>::clone(ports),
    };
    let theme = UiThemeState {
        environment: Arc::new(AsyncMutex::new(RuntimeEnvironment::default())),
        storage: Arc::<Ports>::clone(ports),
        audit: Arc::<Ports>::clone(ports),
        uploads: PathBuf::from("unused"),
    };
    let banner = BannerState {
        store: None,
        audit: Arc::<Ports>::clone(ports),
        revision: Arc::new(Uuid::new_v4),
    };
    (ui, theme, banner)
}

fn access(ports: &Arc<Ports>) -> (AllowedIpState, SsoSettingsState) {
    let allowed_ips = AllowedIpState {
        overlay: Arc::<Ports>::clone(ports),
        general_settings: Arc::new(Mutex::new(SettingsStore::from(Section::GeneralSettings))),
        audit: Arc::<Ports>::clone(ports),
        database_connected: false,
        store_model_in_db: false,
    };
    let sso = SsoSettingsState {
        database: None,
        cipher: Arc::new(DbCipher {
            settings: CipherSettings {
                signing_key: None,
                algorithm: Algorithm::XSalsa20Poly1305,
            },
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        }),
        environment: Arc::new(SharedRuntimeEnvironment::default()),
        audit: Arc::<Ports>::clone(ports),
        store_model_in_db: Arc::<Ports>::clone(ports),
    };
    (allowed_ips, sso)
}

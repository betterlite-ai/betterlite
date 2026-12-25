use crate::state::ServerState;
use crate::state::end_user_identity::production_cache;
use crate::state::shared::routed_stores;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::session_token_codec::builders::SessionTokenCodec;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::Sections;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_management::login_throttle::error::LoginThrottleError;
use betterlite_server_management::login_throttle::local::{
    MAX_TRACKED_BLOCKS, MAX_TRACKED_COUNTERS, local_stores_with_limits, system_clock,
};
use betterlite_server_management::login_throttle::throttle::ThrottleRuntime;
use betterlite_server_management::password_policy::breach::{
    BreachChecker, HIBP_RANGE_API_BASE, HIBP_TIMEOUT,
};
use betterlite_server_management::password_policy::hashing::{OsSalts, PasswordHasher};
use jiff::tz::TimeZoneDatabase;
use std::sync::Arc;
use tokio::sync::OnceCell;

pub(super) struct LoginState {
    pub(super) server: Arc<ServerState>,
    // the configured sections with the database flag set from the store this process actually uses
    pub(super) sections: Sections,
    pub(super) codec: SessionTokenCodec<OsNonces, TracingDiagnostics>,
    pub(super) database: Option<RoutedStores>,
    pub(super) cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub(super) throttle: ThrottleRuntime,
    pub(super) hashing: Arc<PasswordHasher<OsSalts>>,
    pub(super) breach: Arc<BreachChecker>,
    pub(super) zones: TimeZoneDatabase,
    pub(super) urls: CustomUrls,
    pub(super) redis: OnceCell<Option<Arc<RedisCache>>>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum BuildError {
    #[error("login throttle could not start")]
    Throttle(#[from] LoginThrottleError),
    #[error("HIBP client could not start")]
    Http(#[from] HttpError),
    #[error("login cache could not start")]
    Cache,
}

impl LoginState {
    pub(super) fn build(server: &Arc<ServerState>) -> Result<Self, BuildError> {
        let database = routed_stores(server);
        let sections = login_sections(server, database.is_some());
        let clock = system_clock();
        let stores =
            local_stores_with_limits(Arc::clone(&clock), MAX_TRACKED_COUNTERS, MAX_TRACKED_BLOCKS)?;
        let client = ProxiedClient::outbound(&server.executor.client.policy)?;
        Ok(Self {
            server: Arc::clone(server),
            codec: SessionTokenCodec {
                cipher: StoredCipher {
                    settings: server.config.general_settings.cipher.clone(),
                    nonces: OsNonces,
                    diagnostics: TracingDiagnostics,
                },
                max_ui_session_budget: sections.session_token_codec.max_ui_session_budget,
                cli_expiration_hours: sections.session_token_codec.cli_expiration_hours,
            },
            redis: OnceCell::new(),
            database,
            cache: production_cache(&sections.auth_cache).ok_or(BuildError::Cache)?,
            throttle: ThrottleRuntime {
                stores,
                clock,
                redis: None,
            },
            hashing: Arc::new(PasswordHasher::new(OsSalts, 4)),
            breach: Arc::new(BreachChecker {
                client,
                base: HIBP_RANGE_API_BASE.to_owned(),
                timeout: HIBP_TIMEOUT,
                enabled: sections.password_policy.check_breached_passwords,
            }),
            zones: TimeZoneDatabase::from_env(),
            urls: CustomUrls {
                proxy_base_url: sections.proxy_base_url.proxy_base_url.clone(),
            },
            sections,
        })
    }
}

fn login_sections(server: &ServerState, database_configured: bool) -> Sections {
    // the CLI exports general_settings.database_url as DATABASE_URL before the proxy reads it
    let mut sections = server.config.sections.as_ref().clone();
    sections.password_login.database_configured = database_configured;
    sections
}

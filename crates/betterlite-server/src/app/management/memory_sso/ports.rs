use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::agent_store::AgentIdentityStore;
use betterlite_auth::agent_store::cache::ManagementObjectCache;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_auth::session_token_codec::builders::SessionTokenCodec;
use betterlite_auth::sso_mappings::repository::DatabaseSsoSettings;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::lock::{LockError, SystemJitter};
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_http::tls::TlsError;
use betterlite_mcp::credential_contracts::byok_cache::SystemClock;
use betterlite_mcp::sso_assertions::cache::SsoAssertionCache;
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::saml_entrypoints::fetch::ProxiedMetadataFetcher;
use betterlite_server_management::scim_access_reconciliation::membership::proxy_admin;
use betterlite_server_management::sso::Ports;
use betterlite_server_management::sso::dashboard::Database;
use betterlite_server_management::sso_login_entry::state::{GoogleLogin, SharedEntropy};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use thiserror::Error;

use super::people::{UserEffects, UserRows};
use super::teams::GroupTeams;
use crate::app::management::onboarding::database::Database as KeyDatabase;
use crate::routes::team_create::engine;
use crate::routes::team_member_writes::{NativeEnrollment, enrollment};
use crate::routes::user_management::Engine as UserEngine;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

type UserCache = AuthCache<DualCache<LocalMemoryOps>>;
pub(super) type SsoPorts = Ports<RedisCache, UserCache, UserEffects, AgentIdentityStore>;
type SsoDatabase = Database<UserEffects, AgentIdentityStore>;

#[derive(Debug, Error)]
pub(super) enum SsoPortsError {
    #[error("the SAML metadata client cannot be built")]
    Fetcher(#[from] TlsError),
    #[error("the SSO user writes have no randomness for their retries")]
    Jitter(#[from] LockError),
    #[error("the SSO user creation caller cannot be built")]
    Admin(#[from] AuthError),
    #[error("the SSO user creation caller cannot be read")]
    Caller(#[from] serde_json::Error),
}

// B063's ports over the server's one database, Redis usage cache, user cache and outbound client
pub(super) fn sso_ports(state: &Arc<ServerState>) -> Result<SsoPorts, SsoPortsError> {
    let shared = &state.shared;
    let config = &state.config;
    let cache = &config.sections.mcp_sso_assertion_cache;
    let assertions = SsoAssertionCache {
        ttl: Duration::from_secs(cache.ttl_seconds),
        max_size: cache.max_size,
        clock: Box::new(SystemClock),
        state: Mutex::default(),
    };
    Ok(Ports {
        assertions: Arc::new(DbSsoAssertionStore {
            rows: shared
                .db
                .as_deref()
                .cloned()
                .map(|store| PostgresAssertionRows { store }),
            cipher: StoredCipher {
                settings: config.general_settings.cipher.clone(),
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            cache: Arc::new(assertions),
            // The config sections carry no MCP server auth types, so only a stored oauth2_id_jag row turns retention on.
            config_declares_id_jag: false,
        }),
        database: database(state)?,
        transport: Arc::new(shared.http.clone()),
        fetcher: Arc::new(ProxiedMetadataFetcher::new(&shared.http.policy)?),
        clock: Arc::new(Utc::now),
        google: GoogleLogin::default(),
        entropy: SharedEntropy::default(),
        redis: shared.redis.usage.clone(),
        user: Arc::clone(&shared.auth_cache),
        teams: Arc::new(GroupTeams {
            engine: Arc::new(engine::build(state)),
        }),
        row_count: Arc::clone(&shared.spend_logs_row_count),
    })
}

// the callback's user creation, sync and key writes; None without a database, as LiteLLM's prisma_client is None
fn database(state: &Arc<ServerState>) -> Result<Option<Arc<SsoDatabase>>, SsoPortsError> {
    let (Some(store), Some(stores)) = (state.shared.db.as_ref(), routed_stores(state)) else {
        return Ok(None);
    };
    let Some(lookup) = state.auth_key_validation.user_lookup(state, None) else {
        return Ok(None);
    };
    let auth = proxy_admin()?;
    let (teams, effects) = user_effects(state, &stores);
    let rows = Arc::new(UserRows {
        store: Arc::clone(store),
        jitter: SystemJitter::try_new()?,
    });
    let objects: Arc<dyn ManagementObjectCache> = Arc::<UserCache>::clone(&state.shared.auth_cache);
    Ok(Some(Arc::new(Database {
        rows: Arc::new(DatabaseSsoSettings { stores }),
        org_adder: Arc::<UserEffects>::clone(&effects),
        effects,
        lookup,
        writes: Arc::<UserRows>::clone(&rows),
        cache: Arc::<UserCache>::clone(&state.shared.auth_cache),
        duplicates: Arc::<UserRows>::clone(&rows),
        team_rows: rows,
        team_adder: teams,
        enroller: Arc::new(AgentIdentityStore::from_client(store, Some(objects))),
        keys: Arc::new(KeyDatabase::build(state, store)),
        experimental: Arc::new(session_codec(state)),
        zones: TimeZoneDatabase::bundled(),
        caller: CreateCaller::from_auth(&auth)?,
        auth,
    })))
}

// /user/new's engine and the team enrollment it shares with the default team adder
fn user_effects(
    state: &Arc<ServerState>,
    stores: &RoutedStores,
) -> (Arc<NativeEnrollment>, Arc<UserEffects>) {
    let (teams, audit) = enrollment(state);
    let effects = UserEffects {
        engine: Arc::new(UserEngine {
            server: Arc::clone(state),
            stores: Some(stores.clone()),
            teams: Arc::clone(&teams),
            audit,
        }),
        stores: stores.clone(),
        tasks: state.auth_key_lookup.tasks.clone(),
    };
    (teams, Arc::new(effects))
}

// the experimental UI session token the browser session mints when its config asks for one
fn session_codec(state: &ServerState) -> SessionTokenCodec<OsNonces, TracingDiagnostics> {
    let codec = &state.config.sections.session_token_codec;
    SessionTokenCodec {
        cipher: StoredCipher {
            settings: state.config.general_settings.cipher.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
        max_ui_session_budget: codec.max_ui_session_budget,
        cli_expiration_hours: codec.cli_expiration_hours,
    }
}

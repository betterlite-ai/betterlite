pub mod budget;
pub mod finops;

mod tests;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::middleware::from_fn_with_state;
use axum::{Extension, Router};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_config::loader::startup::process_environment;
use betterlite_db::database_tls::options::native_connection_options;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_spend::daily_activity_router;
use betterlite_server_spend::user_agent_analytics;
use betterlite_server_spend::user_agent_analytics::state::UserAgentAnalyticsState;
use betterlite_server_spend::user_agent_analytics::store::{
    PostgresAnalyticsStore, UserAgentAnalyticsStore,
};
use deadpool_postgres::{Manager, Pool};
use secrecy::ExposeSecret as _;

use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::cache_activity_routes;
use crate::cache_activity_routes::store::{CacheActivityStore, DatabaseCacheActivityStore};
use crate::management::gateway_request_activity;
use crate::management::gateway_request_activity::GatewayActivityState;
use crate::management::gateway_request_activity::store::{
    GatewayActivityStore, PostgresActivityStore,
};
use crate::routes::{agent_daily_activity, with_request_timeout};
use crate::spend::log_list::LogListState;
use crate::spend::log_list::scope::LogListScope;
use crate::spend::log_list::store::{LogListStore, PostgresLogList};
use crate::spend::log_payload::LogPayloadState;
use crate::spend::log_payload::cold_storage::ColdStorageHandler;
use crate::spend::log_payload::ports::ActiveLoggers;
use crate::spend::log_payload::registry_loggers::RegistryLoggers;
use crate::spend::log_results::LogResultsState;
use crate::spend::log_results::session::SessionAggregateReader;
use crate::spend::log_results::store::{LogResultsStore, PostgresLogResults};
use crate::spend::sessions::SessionsState;
use crate::spend::sessions::expansion::SessionTeamScope;
use crate::spend::sessions::ports::SessionsStore;
use crate::spend::sessions::store::PostgresSessions;
use crate::spend::visibility::postgres::PostgresVisibility;
use crate::spend::visibility::service::SpendLogVisibility;
use crate::spend::{capture_route, spend_routes};
use crate::state::ServerState;
use crate::state::end_user_identity::{production_cache, user_lookup};
use crate::state::shared::shared_stores;

fn report_users(state: &Arc<ServerState>) -> Option<Arc<UserLookup>> {
    let tasks = &state.auth_key_lookup.tasks;
    let settings = &state.end_user_identity.validation.settings;
    // Exports still need a user lookup to answer db_not_connected when the database is absent.
    state
        .auth_key_validation
        .user_lookup(state, Some(tasks))
        .or_else(|| {
            let memory = production_cache(&settings.cache)?;
            user_lookup(None, &memory, settings, tasks)
        })
}

pub(crate) fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let gateway = gateway_request_activity::router(GatewayActivityState {
        store: state
            .shared
            .db
            .as_deref()
            .map(|pool| -> Arc<dyn GatewayActivityStore> {
                Arc::new(PostgresActivityStore {
                    store: PostgresStore::clone(pool),
                })
            }),
        clock: Arc::clone(&state.shared.gateway_requests.clock),
    });
    let cache = cli_writer_store(state).map(|writer| -> Arc<dyn CacheActivityStore> {
        Arc::new(DatabaseCacheActivityStore { store: writer })
    });
    let cache_activity = cache_activity_routes::routes(cache);
    let lookup = report_users(state);
    let visibility = shared_stores(&state.shared)
        .zip(lookup.clone())
        .map(|(stores, users)| {
            Arc::new(SpendLogVisibility {
                store: Arc::new(PostgresVisibility { stores }),
                users,
            })
        });
    let agents = agent_daily_activity::resolver(state, lookup.as_ref());
    let daily = if let Some(users) = lookup {
        let reports = Arc::new(agent_daily_activity::ReportAgents(Arc::clone(&agents)));
        daily_activity_router::routes(agents.rows.stores.clone(), &users, cache_activity, &reports)
    } else {
        tracing::error!("the daily activity reports cannot be built without a user lookup");
        cache_activity
    };
    router
        .merge(daily)
        .merge(with_request_timeout(spend_log_routes(state, visibility)))
        .merge(gateway)
        .merge(agent_daily_activity::routes(state).layer(Extension(agents)))
}

fn spend_log_routes(state: &ServerState, visibility: Option<Arc<SpendLogVisibility>>) -> Router {
    let db = state.shared.db.as_deref();
    let results = db
        .cloned()
        .map(|store| Arc::new(PostgresLogResults { store }));
    let sessions = db
        .cloned()
        .map(|store| -> Arc<dyn SessionsStore> { Arc::new(PostgresSessions { store }) });
    let list = LogListState {
        store: db
            .cloned()
            .map(|store| -> Arc<dyn LogListStore> { Arc::new(PostgresLogList { store }) }),
        sessions: sessions.clone(),
        scope: visibility
            .clone()
            .map(|scope| -> Arc<dyn LogListScope> { scope }),
        enricher: results
            .clone()
            .map(|reader| -> Arc<dyn SessionAggregateReader> { reader }),
    };
    let session = SessionsState {
        store: sessions,
        scope: visibility
            .clone()
            .map(|scope| -> Arc<dyn SessionTeamScope> { scope }),
    };
    let export = LogResultsState {
        store: results.map(|reader| -> Arc<dyn LogResultsStore> { reader }),
    };
    spend_routes::log_routes(
        payload_state(state, visibility),
        export,
        session,
        list,
        capture_route::server_handle(&state.shared),
    )
}

fn payload_state(
    state: &ServerState,
    visibility: Option<Arc<SpendLogVisibility>>,
) -> LogPayloadState {
    let loggers: Arc<dyn ActiveLoggers> = Arc::new(RegistryLoggers {
        registry: Arc::clone(&state.shared.callbacks),
    });
    let storage = &state.config.sections.spend_storage;
    let cold_storage = Arc::new(ColdStorageHandler {
        injected: None,
        selected: storage.cold_storage_custom_logger.clone(),
        loggers: Arc::clone(&loggers),
    });
    LogPayloadState {
        notices: Arc::clone(&state.proxy_diagnostics.notices),
        visibility,
        loggers,
        cold_storage,
    }
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    // LiteLLM's route tables omit the six analytics paths, so the route-match gate would answer 404 and they take the shared key check here
    let auth = AuthSettings {
        master_key: state.config.general_settings.master_key.clone(),
        routes: state.config.sections.auth_route_patterns.clone(),
    };
    let guarded = analytics_routes(state)
        .route_layer(from_fn_with_state(auth, auth_route_patterns::stage))
        .layer(Extension(Arc::clone(state)));
    router.merge(with_request_timeout(guarded))
}

fn analytics_routes(state: &ServerState) -> Router {
    user_agent_analytics::routes(UserAgentAnalyticsState {
        store: state
            .shared
            .db
            .as_deref()
            .map(|pool| -> Arc<dyn UserAgentAnalyticsStore> {
                Arc::new(PostgresAnalyticsStore {
                    store: PostgresStore::clone(pool),
                })
            }),
        clock: Arc::clone(&state.shared.gateway_requests.clock),
    })
}

#[cfg_attr(test, mutants::skip)]
pub fn start(_state: &Arc<ServerState>) -> Ready<()> {
    // the area owner fills this startup step
    ready(())
}

// The proxy reads the URL the CLI wrote before Prisma starts: general_settings.database_url, else DATABASE_URL, else the DATABASE_* parts.
pub(crate) fn cli_writer_store(state: &Arc<ServerState>) -> Option<Arc<PostgresStore>> {
    let secrets = SecretLookup::environment_only();
    let resolved = state
        .config
        .sections
        .database_urls
        .cli_writer_url(&process_environment(), &secrets);
    let url = match resolved {
        Ok(Some(url)) => url,
        Ok(None) => return None,
        Err(error) => {
            tracing::error!(%error, "the configured database URL cannot be resolved");
            return None;
        }
    };
    let pool = postgres_pool(url.expose_secret())?;
    Some(Arc::new(PostgresStore { pool: Some(pool) }))
}

fn postgres_pool(database_url: &str) -> Option<Pool> {
    let options = match native_connection_options(database_url) {
        Ok(options) => options,
        Err(error) => {
            tracing::error!(%error, "the database URL cannot open the proxy pool");
            return None;
        }
    };
    let manager = Manager::new(options.config, options.tls);
    match Pool::builder(manager).build() {
        Ok(pool) => Some(pool),
        Err(error) => {
            tracing::error!(%error, "the proxy pool cannot be built");
            None
        }
    }
}

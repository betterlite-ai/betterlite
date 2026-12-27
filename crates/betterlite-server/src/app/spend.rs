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
use crate::state::ServerState;
use crate::state::end_user_identity::{production_cache, user_lookup};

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
    let store = cli_writer_store(state);
    let cache = store.map(|writer| -> Arc<dyn CacheActivityStore> {
        Arc::new(DatabaseCacheActivityStore { store: writer })
    });
    let cache_activity = cache_activity_routes::routes(cache);
    let lookup = report_users(state);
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
        .merge(gateway)
        .merge(agent_daily_activity::routes(state).layer(Extension(agents)))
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

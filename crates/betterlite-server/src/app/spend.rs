pub mod budget;
pub mod finops;

use std::future::{Ready, ready};
use std::sync::Arc;

use axum::Router;
use betterlite_config::loader::startup::process_environment;
use betterlite_db::database_tls::options::native_connection_options;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_spend::daily_activity_router;
use deadpool_postgres::{Manager, Pool};
use secrecy::ExposeSecret as _;

use crate::cache_activity_routes;
use crate::cache_activity_routes::store::{CacheActivityStore, DatabaseCacheActivityStore};
use crate::state::ServerState;
use crate::state::end_user_identity::{production_cache, user_lookup};

pub(crate) fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let store = cli_writer_store(state);
    let cache = store.as_ref().map(|writer| -> Arc<dyn CacheActivityStore> {
        Arc::new(DatabaseCacheActivityStore {
            store: Arc::clone(writer),
        })
    });
    let cache_activity = cache_activity_routes::routes(cache);
    let tasks = &state.auth_key_lookup.tasks;
    let settings = &state.end_user_identity.validation.settings;
    // the slot builds no lookup without a database, and the export route still needs one to answer db_not_connected
    let lookup = state
        .auth_key_validation
        .user_lookup(state, Some(tasks))
        .or_else(|| {
            production_cache(&settings.cache)
                .and_then(|memory| user_lookup(None, &memory, settings, tasks))
        });
    let Some(users) = lookup else {
        tracing::error!("the daily activity routes cannot be built without a user lookup");
        return router.merge(cache_activity);
    };
    router.merge(daily_activity_router::routes(store, &users, cache_activity))
}

#[cfg_attr(test, mutants::skip)]
pub fn mount_public(router: Router, _state: &Arc<ServerState>) -> Router {
    // the area owner adds its public routes
    router.merge(Router::new())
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

pub mod budget;
pub mod finops;

mod accounts;
mod alerts;
mod billing;
mod estimates;
pub(crate) mod policy;
mod reports;
mod secrets;
pub mod shadow_eval;
pub(crate) mod tests;
mod writer;

use std::sync::{Arc, PoisonError};

use axum::middleware::from_fn_with_state;
use axum::routing::get_service;
use axum::{Extension, Router};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_config::loader::startup::process_environment;
use betterlite_db::database_tls::options::native_connection_options;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::payload::deps::SystemPayloadClock;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_spend::daily_activity_router;
use betterlite_server_spend::user_agent_analytics;
use betterlite_server_spend::user_agent_analytics::state::UserAgentAnalyticsState;
use betterlite_server_spend::user_agent_analytics::store::{
    PostgresAnalyticsStore, UserAgentAnalyticsStore,
};
use deadpool_postgres::{Manager, Pool};
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use self::accounts::{ServedModels, SpendAccounts, accounts, auth_cache};
use self::billing::capture_handle;
use self::estimates::estimates;
use self::policy::event_policy;
use self::reports::{handles, logs, report_users};
use self::shadow_eval::shadow_eval_startup;
use self::writer::SpendWriter;
use crate::app::callbacks::alerting::spend::SpendSender;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::cache_activity_routes;
use crate::cache_activity_routes::store::{CacheActivityStore, DatabaseCacheActivityStore};
use crate::management::gateway_request_activity;
use crate::management::gateway_request_activity::GatewayActivityState;
use crate::management::gateway_request_activity::store::{
    GatewayActivityStore, PostgresActivityStore,
};
use crate::routes::{agent_daily_activity, with_request_timeout};
use crate::spend::estimates::ports::SystemClock;
use crate::spend::runtime::SpendRuntime;
use crate::spend::spend_routes;
use crate::spend::startup::{
    self, ShadowEvalStartup, SpendSettings, SpendStartup, SpendTrackerParts,
};
use crate::spend::totals;
use crate::spend::totals::prometheus::daily_spend_source;
use crate::spend::totals::state::TotalsState;
use crate::spend::totals::store::{PostgresTotalsStore, TotalsStore};
use crate::state::ServerState;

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
    let agents = agent_daily_activity::resolver(state, lookup.as_ref());
    let daily = if let Some(users) = &lookup {
        let reports = Arc::new(agent_daily_activity::ReportAgents(Arc::clone(&agents)));
        daily_activity_router::routes(agents.rows.stores.clone(), users, cache_activity, &reports)
    } else {
        tracing::error!("the daily activity reports cannot be built without a user lookup");
        cache_activity
    };
    let spend = report_routes(state, lookup);
    finops::mount(router, state)
        .merge(daily)
        .merge(with_request_timeout(spend))
        .merge(gateway)
        .merge(agent_daily_activity::routes(state).layer(Extension(agents)))
}

fn report_routes(state: &ServerState, users: Option<Arc<UserLookup>>) -> Router {
    if let Some(prices) = estimates(state) {
        return spend_routes::routes(handles(state, users, prices));
    }
    // Recorded spend needs neither the cost service nor the tokenizer that estimates require.
    let (sessions, list, results, payload) = logs(state, users);
    let store = state
        .shared
        .db
        .as_deref()
        .map(|database| -> Arc<dyn TotalsStore> {
            Arc::new(PostgresTotalsStore {
                store: database.clone(),
            })
        });
    let totals = TotalsState {
        store,
        prometheus: daily_spend_source(&state.shared.environment, &state.shared.http),
        max_budget: state.config.sections.spend_storage.max_budget,
    };
    spend_routes::log_routes(payload, results, sessions, list, capture_handle(state))
        .route("/global/spend/logs", get_service(totals::routes(totals)))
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

pub async fn start(state: &Arc<ServerState>) {
    let shared = &state.shared;
    let Some(runtime) = shared.spend_runtime.get() else {
        tracing::error!("the lifespan has not installed spend accounting");
        return;
    };
    // the shadow router's first build registers its check loggers, so it runs before the registry lock is taken
    let shadow_eval = shadow_eval_startup(state, &runtime.tasks)
        .inspect_err(|error| tracing::error!("the shadow eval logger cannot start: {error}"))
        .ok()
        .flatten();
    let started = {
        let lock = shared.callbacks.write();
        let mut registry = lock.unwrap_or_else(PoisonError::into_inner);
        startup::start(startup_inputs(state, runtime, &mut registry, shadow_eval))
    };
    if let Some(producer) = started.await {
        shared.spend_producer.get_or_init(|| producer);
    }
}

fn startup_inputs<'settings>(
    state: &'settings Arc<ServerState>,
    runtime: &Arc<SpendRuntime>,
    registry: &'settings mut CallbackRegistry,
    shadow_eval: Option<ShadowEvalStartup>,
) -> SpendStartup<'settings> {
    let shared = &state.shared;
    let policy = &state.config.sections.spend_storage;
    let picker = SpendSettings {
        registry,
        environment: &shared.environment,
        spend_updates: policy.spend_updates,
        policy: event_policy(state, &runtime.tasks),
        end_user: EndUserCostTrackingSettings {
            disable_end_user_cost_tracking: policy.disable_end_user_cost_tracking,
            enable_prometheus_only: policy.enable_prometheus_only,
        },
        tasks: runtime.tasks.clone(),
        clock: Arc::new(SystemClock),
        tracebacks: runtime.tracebacks.clone(),
    };
    let db = shared.db.as_deref();
    SpendStartup {
        database: shared.db.clone(),
        settlement: shared.budget.settlement(),
        shadow_spend: budget::shadow_spend(shared),
        shadow_eval,
        parts: db.map(|store| tracker(state, store, runtime, &picker)),
        picker,
    }
}

fn tracker(
    state: &Arc<ServerState>,
    db: &PostgresStore,
    runtime: &Arc<SpendRuntime>,
    picker: &SpendSettings<'_>,
) -> SpendTrackerParts {
    let shared = &state.shared;
    let write = SpendWriter {
        runtime: Arc::clone(runtime),
        policy: Arc::clone(&picker.policy),
        end_user: picker.end_user,
        missing_session_id: state.config.sections.spend_storage.missing_session_id,
        turn_off_message_logging: state
            .config
            .sections
            .logging_privacy
            .turn_off_message_logging,
        redactor: Arc::clone(&state.redactor),
        clock: Arc::new(SystemPayloadClock),
        next_id: Uuid::new_v4,
    };
    let (cache, updates) = auth_cache(state, runtime);
    let access = accounts(state, db, runtime);
    let router = Arc::clone(&shared.router);
    SpendTrackerParts {
        cache,
        updates,
        alerts: Arc::new(SpendSender {
            runtime: shared.proxy_logging.slack_alerting(),
        }),
        write: Arc::new(write),
        batch: Arc::new(SpendCounterScope::default()),
        counters: Arc::<SpendAccounts>::clone(&access),
        deployments: Arc::new(move || -> Option<Arc<dyn ServedDeployments>> {
            let live = router.get()?;
            Some(Arc::new(ServedModels(live.catalog_snapshot())))
        }),
        identity: Some(access),
    }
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

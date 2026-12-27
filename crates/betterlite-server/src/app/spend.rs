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
use secrecy::{ExposeSecret as _, SecretString};

use crate::app::inference::router_calls::slot::chat_calls;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::cache_activity_routes;
use crate::cache_activity_routes::store::{CacheActivityStore, DatabaseCacheActivityStore};
use crate::management::gateway_request_activity;
use crate::management::gateway_request_activity::GatewayActivityState;
use crate::management::gateway_request_activity::store::{
    GatewayActivityStore, PostgresActivityStore,
};
use crate::routes::{agent_daily_activity, with_request_timeout};
use crate::spend::activity::deployments::{activity_state, estimate_router};
use crate::spend::capture_rate::credentials::{
    BillingCredentialError, BillingCredentials, SecretBillingCredentials,
};
use crate::spend::capture_rate::store::{CapturedSpendSource, PostgresCapturedSpend};
use crate::spend::capture_route::handler::CaptureRateHandle;
use crate::spend::diagnostics::state::production_state;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::spend::estimates::ports::SystemClock;
use crate::spend::estimates::router::EstimatesState;
use crate::spend::global_report::store::{GlobalReportStore, PostgresGlobalReportStore};
use crate::spend::log_list::store::{LogListStore, PostgresLogList};
use crate::spend::log_list::{LogListState, scope::LogListScope};
use crate::spend::log_payload::{
    LogPayloadState, cold_storage::ColdStorageHandler, ports::ActiveLoggers,
    registry_loggers::RegistryLoggers,
};
use crate::spend::log_results::store::{LogResultsStore, PostgresLogResults};
use crate::spend::log_results::{LogResultsState, session::SessionAggregateReader};
use crate::spend::reports::store::{PostgresScopedReportStore, ScopedReportStore};
use crate::spend::sessions::{
    SessionsState, expansion::SessionTeamScope, ports::SessionsStore, store::PostgresSessions,
};
use crate::spend::spend_routes::{self, SpendRouteHandles};
use crate::spend::tag_reports::store::{PostgresTagReportStore, TagReportStore};
use crate::spend::totals::store::{PostgresTotalsStore, TotalsStore};
use crate::spend::totals::{prometheus::daily_spend_source, state::TotalsState};
use crate::spend::visibility::{postgres::PostgresVisibility, service::SpendLogVisibility};
use crate::state::ServerState;
use crate::state::end_user_identity::{production_cache, user_lookup};
use crate::state::shared::{Shared, shared_stores};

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
    let gateway =
        gateway_request_activity::router(GatewayActivityState {
            store: state.shared.db.as_deref().cloned().map(
                |store| -> Arc<dyn GatewayActivityStore> {
                    Arc::new(PostgresActivityStore { store })
                },
            ),
            clock: Arc::clone(&state.shared.gateway_requests.clock),
        });
    let store = cli_writer_store(state);
    let cache = store.map(|writer| -> Arc<dyn CacheActivityStore> {
        Arc::new(DatabaseCacheActivityStore { store: writer })
    });
    let cache_activity = cache_activity_routes::routes(cache);
    let lookup = report_users(state);
    let spend = estimates(state).map_or_else(Router::new, |prices| {
        report_routes(state, lookup.clone(), prices)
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
        .merge(spend)
        .merge(gateway)
        .merge(agent_daily_activity::routes(state).layer(Extension(agents)))
}

impl BillingCredentials for Shared {
    fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        SecretBillingCredentials {
            lookup: &self.secrets,
            environment: &self.environment,
        }
        .admin_key()
    }
}

fn log_payload(
    state: &ServerState,
    visibility: Option<Arc<SpendLogVisibility>>,
) -> LogPayloadState {
    let loggers: Arc<dyn ActiveLoggers> = Arc::new(RegistryLoggers {
        registry: Arc::clone(&state.shared.callbacks),
    });
    let storage = &state.config.sections.spend_storage;
    LogPayloadState {
        visibility,
        cold_storage: Arc::new(ColdStorageHandler {
            injected: None,
            selected: storage.cold_storage_custom_logger.clone(),
            loggers: Arc::clone(&loggers),
        }),
        loggers,
    }
}

fn estimates(state: &ServerState) -> Option<Arc<EstimatesState>> {
    let cost = state
        .cost_service
        .service
        .as_ref()
        .inspect_err(|error| tracing::error!(%error, "spend reports need the cost service"))
        .ok()?;
    let calls = chat_calls(state)
        .inspect_err(|error| tracing::error!(%error, "spend reports need the chat tokenizer"))
        .ok()?;
    Some(Arc::new(EstimatesState {
        cost: Arc::clone(cost),
        counter: Arc::new(TokenizerCounter {
            counter: Arc::clone(&calls.counter),
        }),
        router: estimate_router(state),
        clock: Arc::new(SystemClock),
    }))
}

fn logs(
    state: &ServerState,
    users: Option<Arc<UserLookup>>,
) -> (
    SessionsState,
    LogListState,
    LogResultsState,
    LogPayloadState,
) {
    let shared = &state.shared;
    let scope = shared_stores(shared).zip(users).map(|(stores, lookup)| {
        Arc::new(SpendLogVisibility {
            store: Arc::new(PostgresVisibility { stores }),
            users: lookup,
        })
    });
    let db = || shared.db.as_deref().cloned();
    let sessions = SessionsState {
        store: db().map(|store| -> Arc<dyn SessionsStore> { Arc::new(PostgresSessions { store }) }),
        scope: scope
            .clone()
            .map(|view| -> Arc<dyn SessionTeamScope> { view }),
    };
    let results = db().map(|store| Arc::new(PostgresLogResults { store }));
    let log_list = LogListState {
        store: db().map(|store| -> Arc<dyn LogListStore> { Arc::new(PostgresLogList { store }) }),
        sessions: sessions.store.clone(),
        scope: scope.clone().map(|view| -> Arc<dyn LogListScope> { view }),
        enricher: results
            .clone()
            .map(|reader| -> Arc<dyn SessionAggregateReader> { reader }),
    };
    let log_results = LogResultsState {
        store: results.map(|reader| -> Arc<dyn LogResultsStore> { reader }),
    };
    (sessions, log_list, log_results, log_payload(state, scope))
}

fn report_routes(
    state: &ServerState,
    users: Option<Arc<UserLookup>>,
    prices: Arc<EstimatesState>,
) -> Router {
    let (sessions, log_list, log_results, log_payload) = logs(state, users);
    let shared = &state.shared;
    let database = &shared.db;
    let db = || database.as_deref().cloned();
    let sections = &state.config.sections;
    let urls = &sections.database_urls;
    let diagnostics =
        production_state(database.clone(), urls, &shared.environment, &shared.secrets);
    let totals = TotalsState {
        store: db()
            .map(|store| -> Arc<dyn TotalsStore> { Arc::new(PostgresTotalsStore { store }) }),
        prometheus: daily_spend_source(&shared.environment, &shared.http),
        max_budget: sections.spend_storage.max_budget,
    };
    let capture = CaptureRateHandle {
        spend: db().map(|store| -> Arc<dyn CapturedSpendSource> {
            Arc::new(PostgresCapturedSpend { store })
        }),
        http_get: Arc::new(shared.http.clone()),
        credentials: Arc::<Shared>::clone(shared),
    };
    let scoped = || shared_stores(shared).map(|stores| PostgresScopedReportStore { stores });
    spend_routes::routes(SpendRouteHandles {
        activity: activity_state(state),
        diagnostics,
        totals,
        estimates: prices,
        sessions,
        log_list,
        log_results,
        capture,
        log_payload,
        tag_reports: db()
            .map(|store| -> Arc<dyn TagReportStore> { Arc::new(PostgresTagReportStore { store }) }),
        reports: scoped().map(|reports| -> Arc<dyn ScopedReportStore> { Arc::new(reports) }),
        global_report: scoped().map(|reports| -> Arc<dyn GlobalReportStore> {
            Arc::new(PostgresGlobalReportStore { reports })
        }),
    })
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
        store: state.shared.db.as_deref().cloned().map(
            |store| -> Arc<dyn UserAgentAnalyticsStore> {
                Arc::new(PostgresAnalyticsStore { store })
            },
        ),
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
    let urls = &state.config.sections.database_urls;
    let url = urls
        .cli_writer_url(&process_environment(), &secrets)
        .inspect_err(
            |error| tracing::error!(%error, "the configured database URL cannot be resolved"),
        )
        .ok()??;
    let options = native_connection_options(url.expose_secret())
        .inspect_err(|error| tracing::error!(%error, "the database URL cannot open the proxy pool"))
        .ok()?;
    let manager = Manager::new(options.config, options.tls);
    let pool = Pool::builder(manager)
        .build()
        .inspect_err(|error| tracing::error!(%error, "the proxy pool cannot be built"))
        .ok()?;
    Some(Arc::new(PostgresStore { pool: Some(pool) }))
}

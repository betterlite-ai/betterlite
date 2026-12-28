pub mod budget;
pub mod finops;

mod accounts;
mod activity;
mod alerts;
mod billing;
mod estimates;
pub(crate) mod policy;
mod reports;
mod secrets;
pub(crate) mod tests;
mod writer;

use std::sync::{Arc, PoisonError};

use axum::{Extension, Router};
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_config::loader::startup::process_environment;
use betterlite_db::database_tls::options::native_connection_options;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::payload::deps::SystemPayloadClock;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use deadpool_postgres::{Manager, Pool};
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use self::accounts::{ServedModels, SpendAccounts, accounts, auth_cache};
use self::activity::{activity_routes, guarded_analytics};
use self::billing::capture_handle;
use self::estimates::estimates;
use self::policy::event_policy;
use self::reports::{handles, logs, report_users};
use self::writer::SpendWriter;
use crate::app::callbacks::alerting::spend::SpendSender;
use crate::routes::with_request_timeout;
use crate::spend::estimates::ports::SystemClock;
use crate::spend::runtime::SpendRuntime;
use crate::spend::spend_routes;
use crate::spend::startup::{self, SpendSettings, SpendStartup, SpendTrackerParts};
use crate::state::ServerState;

pub(crate) fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let lookup = report_users(state);
    let (daily, analytics) = activity_routes(state, lookup.clone());
    let spend = if let Some(prices) = estimates(state) {
        spend_routes::routes(handles(state, lookup, prices))
    } else {
        let (sessions, list, results, payload) = logs(state, lookup);
        spend_routes::log_routes(payload, results, sessions, list, capture_handle(state))
    };
    router
        .merge(daily)
        .merge(with_request_timeout(spend))
        .merge(analytics)
}

pub fn mount_public(router: Router, state: &Arc<ServerState>) -> Router {
    router.merge(with_request_timeout(
        guarded_analytics(state).layer(Extension(Arc::clone(state))),
    ))
}

// The proxy reads the URL the CLI wrote before Prisma starts: general_settings.database_url, else DATABASE_URL, else the DATABASE_* parts.
pub(crate) fn cli_writer_store(state: &Arc<ServerState>) -> Option<Arc<PostgresStore>> {
    let secrets = SecretLookup::environment_only();
    let urls = &state.config.sections.database_urls;
    let url = urls
        .cli_writer_url(&process_environment(), &secrets)
        .inspect_err(|error| tracing::error!(%error, "cannot resolve the database URL"))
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

pub async fn start(state: &Arc<ServerState>) {
    let shared = &state.shared;
    let Some(runtime) = shared.spend_runtime.get() else {
        tracing::error!("the lifespan has not installed spend accounting");
        return;
    };
    let started = {
        let lock = shared.callbacks.write();
        let mut registry = lock.unwrap_or_else(PoisonError::into_inner);
        startup::start(startup_inputs(state, runtime, &mut registry))
    };
    if let Some(producer) = started.await {
        shared.spend_producer.get_or_init(|| producer);
    }
}

fn startup_inputs<'settings>(
    state: &'settings Arc<ServerState>,
    runtime: &Arc<SpendRuntime>,
    registry: &'settings mut CallbackRegistry,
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
        shadow_eval: None,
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

pub mod budget;
pub mod finops;

mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use axum::{Extension, Router};
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::spend_storage::{
    ENV_MAX_PROMPT_LENGTH, ENV_STORE_PROMPTS, runtime_max_prompt_length, runtime_store_prompts,
};
use betterlite_db::database_tls::options::native_connection_options;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend_attribution::access_groups::ServedDeployments;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::payload::deps::{PayloadClock, SystemPayloadClock};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::spend_bodies::SpendStoragePolicy;
use betterlite_logging::spend_sanitize::SpendSanitizePolicy;
use betterlite_redact::secret::Redactor;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde::Serialize;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::alerting::budget_alerts::{BudgetAlerts, CustomerSpend};
use crate::app::callbacks::alerting::spend::{SpendCache as AlertCache, SpendSender};
use crate::app::inference::response_cache::facade::slot_facade;
use crate::auth::route_match::spend::{activity_routes, guarded_analytics, handles, report_users};
use crate::auth::route_match::spend_accounts::{SpendAccounts, accounts, auth_cache};
use crate::routes::with_request_timeout;
use crate::shared_ports::cache::ResponseCacheSlot;
use crate::spend::activity::deployments::{ServedModels, estimates};
use crate::spend::callbacks::ports::{CallbackAlerts, CallbackSpend, CallbackSpendWrite};
use crate::spend::callbacks::write::RuntimeCallbackSpendWrite;
use crate::spend::estimates::ports::SystemClock;
use crate::spend::payload::{SpendCache, SpendPayloadSettings};
use crate::spend::runtime::SpendRuntime;
use crate::spend::spend_routes;
use crate::spend::startup::{self, SpendSettings, SpendStartup, SpendTrackerParts};
use crate::state::ServerState;

pub(crate) fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let lookup = report_users(state);
    let spend = estimates(state).map_or_else(Router::new, |prices| {
        spend_routes::routes(handles(state, lookup.clone(), prices))
    });
    let (daily, analytics) = activity_routes(state, lookup);
    router.merge(daily).merge(spend).merge(analytics)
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
    let sections = &state.config.sections;
    let policy = &sections.spend_storage;
    let environment = &shared.environment;
    let prompts = environment.get(ENV_STORE_PROMPTS).map(String::as_str);
    let picker = SpendSettings {
        registry,
        environment,
        spend_updates: policy.spend_updates,
        store_bodies: runtime_store_prompts(policy.store_prompts_in_spend_logs, prompts),
        end_user: EndUserCostTrackingSettings {
            disable_end_user_cost_tracking: policy.disable_end_user_cost_tracking,
            enable_prometheus_only: policy.enable_prometheus_only,
        },
        tasks: runtime.tasks.clone(),
        clock: Arc::new(SystemClock),
        tracebacks: runtime.tracebacks.clone(),
    };
    let settings = SpendPayloadSettings {
        storage: SpendStoragePolicy {
            sanitize: SpendSanitizePolicy {
                store_bodies: policy.store_prompts_in_spend_logs,
                max_string_length: policy.max_string_length_prompt_in_db,
            },
            turn_off_message_logging: sections.logging_privacy.turn_off_message_logging,
        },
        missing_session_id: policy.missing_session_id,
        end_user: picker.end_user,
    };
    let db = shared.db.as_deref();
    SpendStartup {
        database: shared.db.clone(),
        settlement: shared.budget.settlement(),
        shadow_spend: budget::shadow_spend(shared),
        shadow_eval: None,
        parts: db.map(|store| tracker(state, store, runtime, settings)),
        picker,
    }
}

struct SpendWriter {
    runtime: Arc<SpendRuntime>,
    settings: SpendPayloadSettings,
    environment: Arc<Mutex<BTreeMap<String, String>>>,
    cache: Arc<ResponseCacheSlot>,
    redactor: Arc<Redactor>,
    clock: Arc<dyn PayloadClock>,
    next_id: fn() -> Uuid,
}

#[async_trait]
impl CallbackSpendWrite for SpendWriter {
    async fn write(&self, spend: &CallbackSpend<'_>) -> bool {
        let mut settings = self.settings;
        let sanitize = &mut settings.storage.sanitize;
        {
            let environment = self.environment.lock().await;
            let value = |name| environment.get(name).map(String::as_str);
            sanitize.store_bodies =
                runtime_store_prompts(sanitize.store_bodies, value(ENV_STORE_PROMPTS));
            sanitize.max_string_length =
                runtime_max_prompt_length(sanitize.max_string_length, value(ENV_MAX_PROMPT_LENGTH));
        }
        let cache = self.cache.get().and_then(|configured| {
            slot_facade(&configured, Arc::clone(&self.redactor))
                .inspect_err(|error| tracing::warn!(%error, "spend logs cannot derive cache keys"))
                .ok()
                .map(|facade| -> Arc<dyn SpendCache + Send + Sync> { Arc::new(facade) })
        });
        RuntimeCallbackSpendWrite {
            runtime: Arc::clone(&self.runtime),
            settings,
            cache,
            clock: Arc::clone(&self.clock),
            session_uuid: (self.next_id)().to_string(),
        }
        .write(spend)
        .await
    }
}

fn tracker(
    state: &Arc<ServerState>,
    db: &PostgresStore,
    runtime: &Arc<SpendRuntime>,
    settings: SpendPayloadSettings,
) -> SpendTrackerParts {
    let shared = &state.shared;
    let write = SpendWriter {
        runtime: Arc::clone(runtime),
        environment: Arc::clone(&shared.live_secrets.environment),
        cache: Arc::clone(&shared.response_cache),
        redactor: Arc::clone(&state.redactor),
        clock: Arc::new(SystemPayloadClock),
        next_id: Uuid::new_v4,
        settings,
    };
    let (cache, updates) = auth_cache(state, runtime);
    let access = accounts(state, db, runtime);
    let router = shared.router.get();
    SpendTrackerParts {
        cache,
        updates,
        alerts: Arc::new(SpendSender {
            runtime: shared.proxy_logging.slack_alerting(),
        }),
        write: Arc::new(write),
        cache_configured: shared.response_cache.get().is_some(),
        batch: Arc::new(SpendCounterScope::default()),
        counters: Arc::<SpendAccounts>::clone(&access),
        deployments: router.map(|live| -> Arc<dyn ServedDeployments> {
            Arc::new(ServedModels(live.catalog_snapshot()))
        }),
        identity: Some(access),
    }
}

// Customer events go directly to the webhook, without fanning a budget alert out to Slack and email.
#[derive(Serialize)]
struct CustomerEvent<'call> {
    event: &'static str,
    event_group: &'static str,
    event_message: String,
    customer_id: &'call str,
    key_alias: Option<&'call str>,
    token: &'call str,
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    spend: Decimal,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    max_budget: Option<Decimal>,
    soft_budget: (),
    user_id: (),
    team_id: (),
    team_alias: (),
    organization_id: (),
    user_email: (),
    projected_exceeded_date: (),
    projected_spend: (),
    alert_emails: (),
    max_budget_alert_emails: (),
}

#[async_trait]
impl CallbackAlerts for SpendSender {
    async fn customer_spend(&self, charge: CustomerSpend<'_>) {
        let (Some(token), Some(customer_id), Some(spend)) =
            (charge.token, charge.end_user_id, charge.response_cost)
        else {
            return;
        };
        let snapshot = self.runtime.snapshot();
        let destinations = snapshot.settings.alerting.unwrap_or_default();
        if !destinations.contains(&AlertDestination::Webhook) {
            return;
        }
        let event = CustomerEvent {
            event: "spend_tracked",
            event_group: "end_user",
            event_message: format!("Customer spend tracked. Customer={customer_id}, spend={spend}"),
            customer_id,
            key_alias: charge.key_alias,
            token,
            spend,
            max_budget: charge.max_budget,
            soft_budget: (),
            user_id: (),
            team_id: (),
            team_alias: (),
            organization_id: (),
            user_email: (),
            projected_exceeded_date: (),
            projected_spend: (),
            alert_emails: (),
            max_budget_alert_emails: (),
        };
        if snapshot.delivery.send_webhook_alert(&event).await.is_err() {
            tracing::warn!("customer spend webhook failed");
        }
    }

    async fn failed_tracking(&self, message: &str, model: &str) {
        let live = self.runtime.snapshot();
        let alerts = BudgetAlerts {
            alerting: live.settings.alerting,
            alert_types: live.settings.alert_types,
            alerting_args: live.settings.alerting_args,
            cache: AlertCache { cache: live.cache },
            sender: SpendSender {
                runtime: Arc::clone(&self.runtime),
            },
        };
        if let Err(error) = alerts.failed_tracking_alert(message, model).await {
            tracing::warn!(%error, "failed to send spend tracking alert");
        }
    }
}

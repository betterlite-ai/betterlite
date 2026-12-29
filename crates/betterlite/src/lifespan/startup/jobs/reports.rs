use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::env_integer::get_env_int;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_db::database_failures::metrics::SystemWallClock;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::finops::metering::clock::SystemClock;
use betterlite_logging::prometheus_query::clock::SystemClock as QueryClock;
use betterlite_logging::prometheus_query::http_transport::HttpPrometheusTransport;
use betterlite_logging::prometheus_query::{PrometheusQuery, PrometheusSettings};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_management::jobs::ptu::attribution::PtuAttribution;
use betterlite_server_management::jobs::ptu::task::{PtuRollupInputs, ScheduledPtuRollup};
use betterlite_server_spend::finops::cloudzero_routes::transport::{
    ProxiedBillingTransport, SystemClock as BillingClock,
};
use betterlite_server_spend::finops::focus::export::FocusLoggerDeps;
use betterlite_server_spend::finops::vantage::export::VantageLogger;
use betterlite_server_spend::finops::vantage::settings::VantageLoggerParams;
use futures_util::future::{FutureExt as _, Shared};
use tokio::sync::Mutex as AsyncMutex;

use super::Jobs;
use crate::background_jobs::adapters::capture_rate::{CaptureRate, CaptureRateParts};
use crate::background_jobs::adapters::fallback_stats::PrometheusFallbackMetric;
use crate::background_jobs::adapters::prometheus_jobs::PrometheusLoggers;
use crate::background_jobs::adapters::ptu_rollup::{PtuRollup, RouterDeployments};
use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::finops::engines::{EngineParts, FocusEngines, MavvrikEngines};
use crate::background_jobs::bodies::finops::setup::{InstallEvents, VantageEvents, VantageFactory};
use crate::background_jobs::bodies::finops::{
    CallbackNames, ExportCallbacks, FinopsExports, GeneralCapacity, Memberships,
};
use crate::background_jobs::bodies::ports::FallbackMetricPort;
use crate::background_jobs::ports::{
    CaptureRateJobs, ExportJob, PtuRollupJobs, SpendExportKind, SpendExportSetup, SpendExports,
};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::{BoxFuture, Clock};
use crate::lifespan::ports::Env;

// LiteLLM loads these CloudZero constants before applying YAML or stored environment variables.
const CLOUDZERO_LIMITS: [&str; 2] = [
    "CLOUDZERO_EXPORT_INTERVAL_MINUTES",
    "CLOUDZERO_MAX_FETCHED_DATA_RECORDS",
];

// Stored settings and the other exporters use the environment after add_deployment.
struct LiveExports(Shared<BoxFuture<'static, Arc<dyn SpendExports>>>);

#[async_trait]
impl SpendExports for LiveExports {
    async fn setup(&self) -> SpendExportSetup {
        self.0.clone().await.setup().await
    }

    async fn job(&self, kind: SpendExportKind) -> Option<ExportJob> {
        self.0.clone().await.job(kind).await
    }

    async fn register_vantage_from_db(&self) {
        self.0.clone().await.register_vantage_from_db().await;
    }
}

struct LiveAttribution(LiveSecrets);

#[async_trait]
impl PtuAttribution for LiveAttribution {
    async fn enabled(&self) -> bool {
        matches!(
            self.0.secret_bool(PTU_COST_ATTRIBUTION_ENV_VAR).await,
            Ok(Some(true))
        )
    }
}

// The first query loads the Prometheus helper after deployment sync, fixing both settings.
pub(super) struct FallbackReports(Shared<BoxFuture<'static, Arc<PrometheusFallbackMetric>>>);

impl FallbackReports {
    pub(super) fn new(environment: Arc<AsyncMutex<Env>>, client: ProxiedClient) -> Self {
        let query = async move {
            let settings = PrometheusSettings::from_lookup(&*environment.lock().await);
            Arc::new(PrometheusFallbackMetric {
                query: PrometheusQuery {
                    settings,
                    transport: HttpPrometheusTransport { client },
                    clock: QueryClock,
                },
            })
        };
        Self(query.boxed().shared())
    }
}

#[async_trait]
impl FallbackMetricPort for FallbackReports {
    async fn fallback_metric(&self) -> Result<String, JobBodyError> {
        self.0.clone().await.fallback_metric().await
    }
}

pub(super) fn ptu(jobs: &Jobs<'_>, database: &DatabaseHandle) -> Arc<dyn PtuRollupJobs> {
    let shared = &jobs.assembled.shared;
    let inputs = PtuRollupInputs {
        store: PostgresStore::clone(&database.store),
        deployments: Arc::new(RouterDeployments {
            router: Arc::clone(&shared.router),
        }),
        lock: Arc::clone(&jobs.model.spend_leases.manager),
        alerts: Some(Arc::clone(&jobs.first.failure_alerts)),
        attribution: Arc::new(LiveAttribution(shared.live_secrets.clone())),
        clock: Arc::new(SystemWallClock),
    };
    Arc::new(PtuRollup::new(Arc::new(ScheduledPtuRollup { inputs })))
}

pub(super) fn capture(
    jobs: &Jobs<'_>,
    database: &DatabaseHandle,
    loggers: Arc<PrometheusLoggers>,
    clock: Arc<dyn Clock>,
) -> Arc<dyn CaptureRateJobs> {
    let shared = &jobs.assembled.shared;
    Arc::new(CaptureRate::new(CaptureRateParts {
        store: Arc::clone(&database.store),
        secrets: shared.secrets.as_ref().clone(),
        environment: Arc::clone(&shared.environment),
        workers: Arc::clone(&jobs.assembled.loaded.values.workers),
        http_get: Arc::new(jobs.assembled.chat.client.clone()),
        publisher: loggers,
        alert: Arc::<DbFailureAlerts>::clone(&jobs.first.failure_alerts),
        clock,
    }))
}

pub(super) fn exports(jobs: &Jobs<'_>, database: &DatabaseHandle) -> Arc<dyn SpendExports> {
    let client = Arc::new(jobs.assembled.chat.client.clone());
    let manager = &jobs.model.spend_leases.manager;
    let lock = Arc::clone(manager);
    let lease = Arc::clone(manager);
    let cipher = Arc::clone(&jobs.assembled.loaded.values.cipher);
    let vantage_loggers = Arc::clone(&jobs.assembled.shared.vantage_loggers);
    let names = callback_names(jobs);
    let general_has_room = install_callbacks(jobs, database, Arc::clone(&client));
    let tasks = jobs.first.tasks.clone();
    let timezone_database = jobs.model.job_settings.timezones.clone();
    let engine_setup = engines(jobs, database, Arc::clone(&client));
    let handle = database.clone();
    let build = async move {
        let (focus_factory, environment) = engine_setup.await;
        let adapter: Arc<dyn SpendExports> = Arc::new(FinopsExports {
            database: handle,
            cipher,
            vantage_loggers,
            names,
            general_has_room,
            cloudzero_loggers: Mutex::default(),
            focus_loggers: Mutex::default(),
            mavvrik_loggers: Vec::new(),
            mavvrik_factory: MavvrikEngines::from(focus_factory.clone()),
            focus_factory,
            environment,
            clock: Arc::new(SystemClock),
            pod_lock: Some(lock),
            tasks,
            cloudzero_transport: ProxiedBillingTransport { client },
            cloudzero_clock: BillingClock,
            timezone_database,
            lease: Some(lease),
        });
        adapter
    };
    Arc::new(LiveExports(build.boxed().shared()))
}

fn engines(
    jobs: &Jobs<'_>,
    database: &DatabaseHandle,
    client: Arc<ProxiedClient>,
) -> BoxFuture<'static, (FocusEngines, Env)> {
    let shared = Arc::clone(&jobs.assembled.shared.environment);
    let aws = Arc::clone(&jobs.assembled.aws);
    let store = Arc::clone(&database.store);
    let process = &jobs.assembled.process_environment;
    let limits = CLOUDZERO_LIMITS
        .into_iter()
        .filter_map(|name| {
            process
                .get(name)
                .map(|text| (name.to_owned(), text.clone()))
        })
        .collect::<Env>();
    Box::pin(async move {
        let mut environment = shared.lock().await.clone();
        for name in CLOUDZERO_LIMITS {
            environment.remove(name);
        }
        environment.extend(limits);
        let parts = EngineParts {
            environment: Arc::new(environment.clone()),
            client,
            aws,
            store,
        };
        (FocusEngines { parts }, environment)
    })
}

fn install_callbacks(
    jobs: &Jobs<'_>,
    database: &DatabaseHandle,
    client: Arc<ProxiedClient>,
) -> GeneralCapacity {
    let process = &jobs.assembled.process_environment;
    let raw = process.get("LITELLM_MAX_CALLBACKS").map(String::as_str);
    let limit = usize::try_from(get_env_int(raw, 100)).unwrap_or_default();
    let yaml = Memberships::from_yaml(limit, &jobs.assembled.loaded.proxy_config.litellm_settings);
    jobs.model.deployment_sync.install_events(VantageEvents {
        yaml,
        loggers: Arc::clone(&jobs.assembled.shared.vantage_loggers),
        build: vantage_factory(jobs, database, client),
    })
}

fn callback_names(jobs: &Jobs<'_>) -> CallbackNames {
    let live = Arc::clone(&jobs.assembled.config_sync.shared.live_config);
    Arc::new(move || -> BoxFuture<'static, ExportCallbacks> {
        let state = Arc::clone(&live);
        Box::pin(async move {
            let config = state.lock().await;
            ExportCallbacks::resolve(&config.litellm_settings)
        })
    })
}

fn vantage_factory(
    jobs: &Jobs<'_>,
    database: &DatabaseHandle,
    client: Arc<ProxiedClient>,
) -> VantageFactory {
    let environment = Arc::clone(&jobs.assembled.shared.environment);
    let aws = Arc::clone(&jobs.assembled.aws);
    let store = Arc::clone(&database.store);
    let tasks = jobs.first.tasks.clone();
    let lock = Arc::clone(&jobs.model.spend_leases.manager);
    Box::new(move || {
        let Ok(guard) = environment.try_lock() else {
            tracing::error!("the environment is busy, skipping Vantage registration");
            return None;
        };
        let current = Arc::new(guard.clone());
        drop(guard);
        let parts = EngineParts {
            environment: Arc::clone(&current),
            client: Arc::clone(&client),
            aws: Arc::clone(&aws),
            store: Arc::clone(&store),
        };
        let pod_lock = Arc::clone(&lock);
        let deps = FocusLoggerDeps {
            factory: FocusEngines { parts },
            clock: Arc::new(SystemClock),
            pod_lock: Some(pod_lock),
            tasks: tasks.clone(),
        };
        match VantageLogger::new(current.as_ref(), VantageLoggerParams::default(), deps) {
            Ok(logger) => Some(Arc::new(logger)),
            Err(error) => {
                tracing::error!(%error, "the Vantage logger could not be created");
                None
            }
        }
    })
}

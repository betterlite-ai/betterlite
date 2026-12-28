use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::settings::JsonValue;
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
use futures_util::future::{FutureExt as _, Shared};
use tokio::sync::Mutex as AsyncMutex;

use super::Jobs;
use crate::background_jobs::adapters::capture_rate::{CaptureRate, CaptureRateParts};
use crate::background_jobs::adapters::fallback_stats::PrometheusFallbackMetric;
use crate::background_jobs::adapters::prometheus_jobs::PrometheusLoggers;
use crate::background_jobs::adapters::ptu_rollup::{PtuRollup, RouterDeployments};
use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::finops::engines::{EngineParts, FocusEngines, MavvrikEngines};
use crate::background_jobs::bodies::finops::{CallbackNames, FinopsExports};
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

// The first setup call follows add_deployment. All four exports share the loggers it builds.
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

impl Jobs<'_> {
    pub(super) fn ptu(&self, database: &DatabaseHandle) -> Arc<dyn PtuRollupJobs> {
        let shared = &self.assembled.shared;
        let inputs = PtuRollupInputs {
            store: PostgresStore::clone(&database.store),
            deployments: Arc::new(RouterDeployments {
                router: Arc::clone(&shared.router),
            }),
            lock: Arc::clone(&self.model.spend_leases.manager),
            alerts: Some(Arc::clone(&self.first.failure_alerts)),
            attribution: Arc::new(LiveAttribution(shared.live_secrets.clone())),
            clock: Arc::new(SystemWallClock),
        };
        Arc::new(PtuRollup::new(Arc::new(ScheduledPtuRollup { inputs })))
    }

    pub(super) fn capture(
        &self,
        database: &DatabaseHandle,
        loggers: Arc<PrometheusLoggers>,
        clock: Arc<dyn Clock>,
    ) -> Arc<dyn CaptureRateJobs> {
        let shared = &self.assembled.shared;
        Arc::new(CaptureRate::new(CaptureRateParts {
            store: Arc::clone(&database.store),
            secrets: shared.secrets.as_ref().clone(),
            environment: Arc::clone(&shared.environment),
            workers: Arc::clone(&self.assembled.loaded.values.workers),
            http_get: Arc::new(self.assembled.chat.client.clone()),
            publisher: loggers,
            alert: Arc::<DbFailureAlerts>::clone(&self.first.failure_alerts),
            clock,
        }))
    }

    pub(super) fn exports(
        &self,
        database: &DatabaseHandle,
        process: &Env,
    ) -> Arc<dyn SpendExports> {
        let client = Arc::new(self.assembled.chat.client.clone());
        let manager = &self.model.spend_leases.manager;
        let lock = Arc::clone(manager);
        let lease = Arc::clone(manager);
        let cipher = Arc::clone(&self.assembled.loaded.values.cipher);
        let vantage_loggers = Arc::clone(&self.assembled.shared.vantage_loggers);
        let names = self.callback_names();
        let tasks = self.first.tasks.clone();
        let timezone_database = self.model.job_settings.timezones.clone();
        let engines = self.engines(database, Arc::clone(&client), process);
        let handle = database.clone();
        let build = async move {
            let (focus_factory, environment) = engines.await;
            let exports: Arc<dyn SpendExports> = Arc::new(FinopsExports {
                database: handle,
                cipher,
                vantage_loggers,
                names,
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
            exports
        };
        Arc::new(LiveExports(build.boxed().shared()))
    }

    fn engines(
        &self,
        database: &DatabaseHandle,
        client: Arc<ProxiedClient>,
        process: &Env,
    ) -> BoxFuture<'static, (FocusEngines, Env)> {
        let shared = Arc::clone(&self.assembled.shared.environment);
        let aws = Arc::clone(&self.assembled.aws);
        let store = Arc::clone(&database.store);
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

    fn callback_names(&self) -> CallbackNames {
        let overlay = Arc::clone(&self.assembled.config_sync.overlay);
        Arc::new(move || -> BoxFuture<'static, Vec<String>> {
            let state = Arc::clone(&overlay);
            Box::pin(async move {
                let live = state.lock().await.live_config();
                let config = live.lock().await;
                let callbacks = config.litellm_settings.get("callbacks");
                match callbacks {
                    Some(JsonValue::String(name)) => vec![name.clone()],
                    Some(JsonValue::Array(names)) => names
                        .iter()
                        .filter_map(JsonValue::as_str)
                        .map(str::to_owned)
                        .collect(),
                    None
                    | Some(
                        JsonValue::Null
                        | JsonValue::Bool(_)
                        | JsonValue::Number(_)
                        | JsonValue::Object(_),
                    ) => Vec::new(),
                }
            })
        })
    }
}

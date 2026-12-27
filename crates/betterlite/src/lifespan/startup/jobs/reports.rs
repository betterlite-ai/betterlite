use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::database_failures::metrics::SystemWallClock;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::finops::metering::clock::SystemClock;
use betterlite_server::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use betterlite_server_management::jobs::ptu::attribution::EnvironmentAttribution;
use betterlite_server_management::jobs::ptu::task::{PtuRollupInputs, ScheduledPtuRollup};
use betterlite_server_spend::finops::cloudzero_routes::transport::{
    ProxiedBillingTransport, SystemClock as BillingClock,
};

use super::Jobs;
use crate::background_jobs::adapters::capture_rate::{CaptureRate, CaptureRateParts};
use crate::background_jobs::adapters::prometheus_jobs::PrometheusLoggers;
use crate::background_jobs::adapters::ptu_rollup::{PtuRollup, RouterDeployments};
use crate::background_jobs::bodies::finops::engines::{EngineParts, FocusEngines, MavvrikEngines};
use crate::background_jobs::bodies::finops::{CallbackNames, FinopsExports};
use crate::background_jobs::ports::{CaptureRateJobs, PtuRollupJobs, SpendExports};
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::{BoxFuture, Clock};
use crate::lifespan::ports::Env;

impl Jobs<'_> {
    pub(super) fn ptu(&self, config: &Config, database: &DatabaseHandle) -> Arc<dyn PtuRollupJobs> {
        let shared = &self.assembled.shared;
        let inputs = PtuRollupInputs {
            store: PostgresStore::clone(&database.store),
            deployments: Arc::new(RouterDeployments {
                router: Arc::clone(&shared.router),
            }),
            lock: Arc::clone(&self.model.spend_leases.manager),
            alerts: Some(Arc::clone(&self.first.failure_alerts)),
            attribution: Arc::new(EnvironmentAttribution {
                configured: config.environment_variables.clone(),
                secrets: Arc::clone(&shared.secrets),
            }),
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
        environment: Env,
    ) -> Arc<dyn SpendExports> {
        let client = Arc::new(self.assembled.chat.client.clone());
        let focus_factory = FocusEngines {
            parts: EngineParts {
                environment: Arc::new(environment.clone()),
                client: Arc::clone(&client),
                aws: Arc::clone(&self.assembled.aws),
                store: Arc::clone(&database.store),
            },
        };
        let manager = &self.model.spend_leases.manager;
        let lock = Arc::clone(manager);
        let lease = Arc::clone(manager);
        Arc::new(FinopsExports {
            database: database.clone(),
            cipher: Arc::clone(&self.assembled.loaded.values.cipher),
            vantage_loggers: Arc::clone(&self.assembled.shared.vantage_loggers),
            names: self.callback_names(),
            cloudzero_loggers: Mutex::default(),
            focus_loggers: Mutex::default(),
            mavvrik_loggers: Vec::new(),
            mavvrik_factory: MavvrikEngines::from(focus_factory.clone()),
            focus_factory,
            environment,
            clock: Arc::new(SystemClock),
            pod_lock: Some(lock),
            tasks: self.first.tasks.clone(),
            cloudzero_transport: ProxiedBillingTransport { client },
            cloudzero_clock: BillingClock,
            timezone_database: self.model.job_settings.timezones.clone(),
            lease: Some(lease),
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

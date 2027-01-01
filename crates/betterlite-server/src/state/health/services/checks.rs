use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::callback_settings::{CallbackEntry, names::CallbackName};
use betterlite_config::sections::langfuse_settings::Settings as LangfuseSettings;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::pointfive_params::PointFiveInitParams;
use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_logging::aws_credentials::AwsCredentials;
use betterlite_logging::datadog::metrics::datadog_metrics::{DatadogMetricsLogger, MetricsDeps};
use betterlite_logging::datadog::metrics::{health as metrics_health, settings::MetricsInit};
use betterlite_logging::datadog_logging::clock::SystemClock as DatadogClock;
use betterlite_logging::datadog_logging::health as datadog_health;
use betterlite_logging::datadog_logging::logger::{DatadogDeps, DatadogLogger, uuid_id};
use betterlite_logging::datadog_logging::settings::DatadogInit;
use betterlite_logging::datadog_logging::transport::PooledTransport;
use betterlite_logging::exporter_options::health::IntegrationHealthStatus;
use betterlite_logging::finops::pointfive::logger::client::{PointFiveService, UploadClientSource};
use betterlite_logging::finops::pointfive::logger::{PointFiveDeps, PointFiveLogger};
use betterlite_logging::finops::pointfive::upload::transport::PointFiveHttp;
use betterlite_logging::galileo::delivery::config::GalileoConfig;
use betterlite_logging::http_analytics_loggers::delivery::PooledDelivery;
use betterlite_logging::langfuse_rest::cache::SystemClock as LangfuseClock;
use betterlite_logging::langfuse_rest::client::{LangfuseClientConfig, build_langfuse_client};
use betterlite_logging::langfuse_settings::export::timeout_seconds;
use betterlite_logging::langfuse_settings::{CredentialRequest, mock_mode, resolve_credentials};
use betterlite_logging::newrelic_agent::backoff::MetricBackoff;
use betterlite_logging::newrelic_agent::health as newrelic_health;
use betterlite_logging::newrelic_agent::init::NewRelicInit;
use betterlite_logging::newrelic_agent::logger::{NewRelicDeps, NewRelicLogger, PACKAGE_VERSION};
use betterlite_logging::newrelic_extraction::ids::SystemUuids;
use betterlite_logging::newrelic_metrics::clock::system_clock;
use betterlite_logging::otel::callbacks::arize_callback::{self, ArizeHealth};
use betterlite_logging::sqs_logging::clock::SystemClock as SqsClock;
use betterlite_logging::sqs_logging::health::DummyHealthPayload;
use betterlite_logging::sqs_logging::settings::{
    Overrides as SqsOverrides, Settings as SqsSettings,
};
use betterlite_logging::sqs_logging::{SqsDeps, SqsLogger};
use indexmap::IndexMap;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::service_error;
use crate::health_services::service_probes::{
    IntegrationChecks, PointFiveSetupError, ServiceTestError,
};
use crate::state::shared::Shared;

mod galileo;

pub(super) struct Checks {
    environment: Arc<dyn EnvironmentLookup + Send + Sync>,
    client: ProxiedClient,
    aws: Arc<dyn AwsCredentials>,
    sqs_entry: Option<CallbackEntry>,
    langfuse: LangfuseSettings,
    pointfive_params: PointFiveInitParams,
    pointfive_service: Arc<dyn UploadClientSource>,
    privacy: PrivacySettings,
    tasks: TaskTracker,
}

impl Checks {
    pub(super) fn new(config: &Config, shared: &Shared) -> Self {
        let sections = &config.sections;
        let environment: Arc<dyn EnvironmentLookup + Send + Sync> =
            Arc::new(shared.environment.clone());
        let pointfive_service = PointFiveService::new(
            Arc::new(PointFiveHttp {
                client: shared.client.clone(),
            }),
            Arc::new(UrlValidator::new(
                SystemResolver,
                &sections.user_url_policy.user_url_allowed_hosts,
                &Verification::Enabled,
            )),
            shared.live_secrets.clone(),
        );
        let sqs_entry = sections
            .callback_settings
            .callback_settings
            .get(CallbackName::AwsSqs.as_str())
            .cloned();
        let pointfive = sections.pointfive_params.params.as_deref();
        Self {
            environment,
            client: shared.client.clone(),
            aws: Arc::new(shared.aws_credentials.clone()),
            sqs_entry,
            langfuse: sections.langfuse_settings.clone(),
            pointfive_params: pointfive.cloned().unwrap_or_default(),
            pointfive_service: Arc::new(pointfive_service),
            privacy: sections.logging_privacy,
            tasks: shared.http.tracker.clone(),
        }
    }
}

enum DatadogCheck {
    Logs,
    Metrics,
}

impl From<&Checks> for NewRelicDeps {
    fn from(checks: &Checks) -> Self {
        Self {
            agent: None,
            privacy: Arc::new(checks.privacy),
            environment: Arc::clone(&checks.environment),
            clock: system_clock(),
            ids: Arc::new(SystemUuids),
            backoff: Arc::new(MetricBackoff::default()),
            version: Some(PACKAGE_VERSION.to_owned()),
            failure_counters: Vec::new(),
        }
    }
}

impl Checks {
    async fn check_datadog(
        &self,
        check: DatadogCheck,
    ) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let transport = Arc::new(PooledTransport {
            client: self.client.clone(),
        });
        let clock = Arc::new(DatadogClock);
        let environment = self.environment.as_ref();
        match check {
            DatadogCheck::Logs => {
                let deps = DatadogDeps {
                    transport,
                    clock,
                    ids: uuid_id,
                    tasks: None,
                };
                let logger = DatadogLogger::new(&DatadogInit::default(), environment, deps)
                    .map_err(service_error)?;
                Ok(datadog_health::async_health_check(&logger).await)
            }
            DatadogCheck::Metrics => {
                let deps = MetricsDeps {
                    transport,
                    clock,
                    tasks: None,
                };
                let logger = DatadogMetricsLogger::new(environment, &MetricsInit::default(), deps)
                    .map_err(service_error)?;
                Ok(metrics_health::async_health_check(&logger).await)
            }
        }
    }

    fn sqs_logger(&self) -> Result<SqsLogger<PooledDelivery>, ServiceTestError> {
        let settings = SqsSettings::resolve(
            &self
                .sqs_entry
                .as_ref()
                .map_or_else(IndexMap::new, CallbackEntry::exposed_variables),
            SqsOverrides::default(),
            self.environment.as_ref(),
        )
        .map_err(service_error)?;
        SqsLogger::new(
            settings,
            SqsDeps {
                delivery: PooledDelivery {
                    client: self.client.clone(),
                },
                credentials: Arc::clone(&self.aws),
                clock: Arc::new(SqsClock),
                health_payload: Arc::new(DummyHealthPayload),
                tasks: self.tasks.clone(),
            },
        )
        .map_err(service_error)
    }
}

#[async_trait]
impl IntegrationChecks for Checks {
    async fn datadog(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        self.check_datadog(DatadogCheck::Logs).await
    }

    async fn datadog_metrics(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        self.check_datadog(DatadogCheck::Metrics).await
    }

    async fn arize(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let checked = arize_callback::health_check(self.environment.as_ref());
        let ArizeHealth::Unhealthy { error_message } = checked else {
            return Ok(IntegrationHealthStatus::healthy());
        };
        Ok(IntegrationHealthStatus::unhealthy(error_message))
    }

    async fn galileo(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let config = GalileoConfig::from_environment(self.environment.as_ref());
        galileo::probe(config, self.client.clone(), &self.tasks).await
    }

    async fn newrelic(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let logger = NewRelicLogger::new(&NewRelicInit::default(), NewRelicDeps::from(self));
        Ok(newrelic_health::async_health_check(&logger))
    }

    async fn sqs(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        Ok(self.sqs_logger()?.async_health_check().await)
    }

    async fn pointfive(&self) -> Result<IntegrationHealthStatus, PointFiveSetupError> {
        // The health route checks the key at init, then the ping reads a fresh client.
        self.pointfive_service
            .upload_client(&self.pointfive_params)
            .await
            .map_err(|error| PointFiveSetupError {
                message: error.to_string(),
            })?;
        let deps = PointFiveDeps {
            source: Arc::clone(&self.pointfive_service),
            given_upload_client: None,
            privacy: Arc::new(self.privacy),
            start_periodic_flush: false,
            tasks: self.tasks.clone(),
            shutdown: CancellationToken::new(),
        };
        let logger = PointFiveLogger::new(self.pointfive_params.clone(), deps);
        Ok(logger.async_health_check().await)
    }

    async fn langfuse_auth_check(&self) -> Result<Option<String>, ServiceTestError> {
        let credentials = resolve_credentials(
            &self.langfuse,
            CredentialRequest {
                public_key: None,
                secret: None,
                secret_key: None,
                host: None,
                allow_env_credentials: true,
            },
        );
        let timeout =
            Duration::try_from_secs_f64(timeout_seconds(&self.langfuse).map_err(service_error)?)
                .map_err(service_error)?;
        let mock = mock_mode(&self.langfuse).map_err(service_error)?;
        let mut transport = self.client.clone();
        transport.network_mock |= mock;
        let client = build_langfuse_client(
            LangfuseClientConfig {
                public_key: credentials.public_key,
                secret_key: credentials.secret_key,
                base_url: credentials.host,
                timeout,
                prompt_cache_ttl: Duration::ZERO,
            },
            Some(transport),
            Arc::new(LangfuseClock),
            self.tasks.clone(),
        )
        .map_err(service_error)?;
        if !mock {
            let _project = client.project_id().await;
        }
        Ok(client.auth_check().await.map(|failure| failure.reason))
    }
}

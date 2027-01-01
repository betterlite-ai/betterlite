use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::callback_settings::{CallbackEntry, names::CallbackName};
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
use betterlite_logging::finops::pointfive::logger::client::{
    PointFiveService, UploadClientSource as _,
};
use betterlite_logging::finops::pointfive::logger::{PointFiveDeps, PointFiveLogger};
use betterlite_logging::finops::pointfive::upload::transport::PointFiveHttp;
use betterlite_logging::galileo::delivery::config::GalileoConfig;
use betterlite_logging::http_analytics_loggers::delivery::PooledDelivery;
use betterlite_logging::langfuse_rest::cache::SystemClock as LangfuseClock;
use betterlite_logging::langfuse_rest::client::{LangfuseClientConfig, build_langfuse_client};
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
use secrecy::SecretString;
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
    sqs_params: IndexMap<String, String>,
    pointfive_params: PointFiveInitParams,
    pointfive_service: Arc<PointFiveService>,
    privacy: PrivacySettings,
    tasks: TaskTracker,
}

impl Checks {
    pub(super) fn new(config: &Config, shared: &Shared) -> Self {
        let environment: Arc<dyn EnvironmentLookup + Send + Sync> =
            Arc::new(shared.environment.clone());
        let pointfive_service = PointFiveService::new(
            Arc::new(PointFiveHttp {
                client: shared.client.clone(),
            }),
            Arc::new(UrlValidator::new(
                SystemResolver,
                &config.sections.user_url_policy.user_url_allowed_hosts,
                &Verification::Enabled,
            )),
            Arc::clone(&environment),
        );
        let sqs_params = config
            .sections
            .callback_settings
            .callback_settings
            .get(CallbackName::AwsSqs.as_str())
            .map_or_else(IndexMap::new, CallbackEntry::exposed_variables);
        Self {
            environment,
            client: shared.client.clone(),
            aws: Arc::new(shared.aws_credentials.clone()),
            sqs_params,
            pointfive_params: config
                .sections
                .pointfive_params
                .params
                .as_deref()
                .cloned()
                .unwrap_or_default(),
            pointfive_service: Arc::new(pointfive_service),
            privacy: config.sections.logging_privacy,
            tasks: shared
                .audit
                .tasks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        }
    }
}

#[async_trait]
impl IntegrationChecks for Checks {
    async fn datadog(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let logger = DatadogLogger::new(
            &DatadogInit::default(),
            self.environment.as_ref(),
            DatadogDeps {
                transport: Arc::new(PooledTransport {
                    client: self.client.clone(),
                }),
                clock: Arc::new(DatadogClock),
                ids: uuid_id,
                tasks: None,
            },
        )
        .map_err(service_error)?;
        Ok(datadog_health::async_health_check(&logger).await)
    }

    async fn datadog_metrics(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let logger = DatadogMetricsLogger::new(
            self.environment.as_ref(),
            &MetricsInit::default(),
            MetricsDeps {
                transport: Arc::new(PooledTransport {
                    client: self.client.clone(),
                }),
                clock: Arc::new(DatadogClock),
                tasks: None,
            },
        )
        .map_err(service_error)?;
        Ok(metrics_health::async_health_check(&logger).await)
    }

    async fn arize(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let answer = match arize_callback::health_check(self.environment.as_ref()) {
            ArizeHealth::Healthy { .. } => IntegrationHealthStatus::healthy(),
            ArizeHealth::Unhealthy { error_message } => {
                IntegrationHealthStatus::unhealthy(error_message)
            }
        };
        Ok(answer)
    }

    async fn galileo(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let config = GalileoConfig::from_environment(self.environment.as_ref());
        galileo::probe(config, self.client.clone()).await
    }

    async fn newrelic(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let logger = NewRelicLogger::new(
            &NewRelicInit::default(),
            NewRelicDeps {
                agent: None,
                privacy: Arc::new(self.privacy),
                environment: Arc::clone(&self.environment),
                clock: system_clock(),
                ids: Arc::new(SystemUuids),
                backoff: Arc::new(MetricBackoff::default()),
                version: Some(PACKAGE_VERSION.to_owned()),
                failure_counters: Vec::new(),
            },
        );
        Ok(newrelic_health::async_health_check(&logger))
    }

    async fn sqs(&self) -> Result<IntegrationHealthStatus, ServiceTestError> {
        let settings = SqsSettings::resolve(
            &self.sqs_params,
            SqsOverrides::default(),
            self.environment.as_ref(),
        )
        .map_err(service_error)?;
        let logger = SqsLogger::new(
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
        .map_err(service_error)?;
        Ok(logger.async_health_check().await)
    }

    async fn pointfive(&self) -> Result<IntegrationHealthStatus, PointFiveSetupError> {
        let upload = self
            .pointfive_service
            .upload_client(&self.pointfive_params)
            .await
            .map_err(|error| PointFiveSetupError {
                message: error.to_string(),
            })?;
        let logger = PointFiveLogger::new(
            self.pointfive_params.clone(),
            PointFiveDeps {
                source: Arc::<PointFiveService>::clone(&self.pointfive_service),
                given_upload_client: Some(upload),
                global_message_redaction: self.privacy.turn_off_message_logging,
                start_periodic_flush: false,
                tasks: self.tasks.clone(),
                shutdown: CancellationToken::new(),
            },
        );
        Ok(logger.async_health_check().await)
    }

    async fn langfuse_auth_check(&self) -> Result<Option<String>, ServiceTestError> {
        let lookup = |name| {
            self.environment
                .lookup(name)
                .filter(|text| !text.is_empty())
        };
        let base_url = lookup("LANGFUSE_HOST")
            .or_else(|| lookup("LANGFUSE_BASE_URL"))
            .unwrap_or_else(|| String::from("https://cloud.langfuse.com"));
        let client = build_langfuse_client(
            LangfuseClientConfig {
                public_key: lookup("LANGFUSE_PUBLIC_KEY"),
                secret_key: lookup("LANGFUSE_SECRET_KEY").map(SecretString::from),
                base_url,
                timeout: Duration::from_secs(5),
                prompt_cache_ttl: Duration::ZERO,
            },
            Some(self.client.clone()),
            Arc::new(LangfuseClock),
            self.tasks.clone(),
        )
        .map_err(service_error)?;
        Ok(client.auth_check().await.map(|failure| failure.reason))
    }
}

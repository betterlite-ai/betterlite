use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::credentials::chain::{AwsCredentialChain, ChainError};
use betterlite_config::loader::startup::process_environment;
#[cfg(any(test, feature = "testing"))]
use betterlite_config::sections::health_readiness::Settings as HealthReadinessSettings;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::ports::StreamAssembler;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prometheus::collector_registry::CollectorRegistry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::python_hooks::PythonHooks;

use super::ServerError;
use super::logging_start::start_logging;
use crate::admission_control::in_flight::InFlightRequests;
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use crate::state::shared::Shared;

struct SharedValues {
    catalog: Arc<ModelCatalog>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
    python_hooks: Arc<PythonHooks>,
    stream_assembler: Arc<dyn StreamAssembler>,
    graceful_timeout: Duration,
}

// the one AWS credential chain the process shares; the same environment-only lookup the CLI writer uses
fn assemble(values: SharedValues) -> Result<Shared, ChainError> {
    let secrets = SecretLookup::environment_only();
    let aws_credentials = AwsCredentialChain::from_environment(
        values.environment.clone(),
        &values.client,
        Arc::new(secrets),
    )?;
    let prometheus_registry = Arc::new(CollectorRegistry::default());
    let in_flight = Arc::new(InFlightRequests::new(Arc::clone(&prometheus_registry)));
    let counter: Arc<dyn InFlightCounter> = Arc::<InFlightRequests>::clone(&in_flight);
    let shutdown = Arc::new(ShutdownState::new(counter, values.graceful_timeout));
    let http = values.client.clone();
    Ok(Shared {
        bundled_catalog: values.catalog,
        client: values.client,
        http,
        aws_credentials,
        environment: values.environment,
        python_hooks: values.python_hooks,
        stream_assembler: values.stream_assembler,
        prometheus_registry,
        in_flight,
        shutdown,
    })
}

#[cfg(any(test, feature = "testing"))]
pub(crate) fn shared(
    bundled_catalog: Arc<ModelCatalog>,
    client: ProxiedClient,
    environment: BTreeMap<String, String>,
) -> Result<Shared, ChainError> {
    let values = SharedValues {
        catalog: bundled_catalog,
        client,
        environment,
        python_hooks: Arc::new(PythonHooks::new(None)),
        stream_assembler: Arc::new(ChatStreamAssembler),
        graceful_timeout: HealthReadinessSettings::default().graceful_shutdown_timeout,
    };
    assemble(values)
}

// tests hand shared their own map, so only the server root reads the process environment
pub(crate) fn shared_from_process(
    config: &Config,
    executor: &ChatExecutor,
    python_hooks: Arc<PythonHooks>,
) -> Result<Arc<Shared>, ChainError> {
    let values = SharedValues {
        catalog: Arc::clone(&executor.bundled_catalog),
        client: executor.client.clone(),
        environment: process_environment(),
        python_hooks,
        stream_assembler: Arc::new(ChatStreamAssembler),
        graceful_timeout: config.sections.health_readiness.graceful_shutdown_timeout,
    };
    Ok(Arc::new(assemble(values)?))
}

pub(crate) fn start_logging_empty(
    config: &Config,
    stream_assembler: Arc<dyn StreamAssembler>,
) -> Result<LoggingWiring, ServerError> {
    start_logging(
        config,
        CallbackRegistry::new(config.sections.callback_settings.max_callbacks),
        stream_assembler,
    )
}

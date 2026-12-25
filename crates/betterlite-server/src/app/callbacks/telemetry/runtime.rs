use std::sync::Arc;

use betterlite_logging::http_analytics_loggers::clock::SystemClock;
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::proxy_runtime::runtime::{ProxyRuntimeInputs, build_proxy_runtime};
use betterlite_logging::otel::proxy_runtime::sources::ProxyTraceSources;
use betterlite_logging::registry::catalog::CatalogInputs;
use betterlite_logging::registry::catalog::otel::attributes::AttributeSettings;
use betterlite_logging::registry::catalog::otel::otlp_http_clients;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Local;

use super::TelemetryError;
use super::stream_output::LangfuseStreamAssembler;

// B10007's one runtime, built before the catalog resolves a name, so the V2 arms, the auth adapters and the tenant fan-out share it
pub fn proxy_runtime(inputs: &CatalogInputs) -> Result<Arc<LoggerRuntime>, TelemetryError> {
    let config = inputs.config.as_ref();
    let environment = Arc::clone(&inputs.env);
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(TelemetryError::Redactor)?;
    let assembler = LangfuseStreamAssembler {
        redactor: Arc::new(redactor),
        clock: Arc::new(SystemClock),
    };
    let sources = Arc::new(ProxyTraceSources::new(environment.as_ref()));
    let otel = &config.sections.otel_settings;
    build_proxy_runtime(ProxyRuntimeInputs {
        config,
        environment,
        http_clients: otlp_http_clients(inputs).map_err(TelemetryError::Clients)?,
        callback_settings: Arc::new(AttributeSettings::from_settings(otel)),
        configured_exclusions: otel.configured_excluded_services.clone(),
        assembler: Arc::new(assembler),
        utc_offset: *Local::now().offset(),
        sources,
    })
    .map_err(TelemetryError::Runtime)
}

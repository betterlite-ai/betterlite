mod call_logging;
pub mod fallbacks;
mod guardrail_phase;
mod json;
mod logging;
mod request_setup;
mod router_branch;
mod standalone;
pub mod step;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::fallback_errors::FallbackErrors;
use betterlite_config::sections::pre_call::Settings as PreCallSection;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::Redactor;
use http::request::Parts;

use betterlite_server_management::pre_call::failure::{PreCallError, PreCallFailure};
use betterlite_server_management::pre_call::key::PreCallKey;
use betterlite_server_management::pre_call::ports::PreCallPorts;
use betterlite_server_management::pre_call::rewrites::CliOverrides;
use betterlite_server_management::pre_call::route_type::RouteType;

// everything a route knows about the request before the step runs; data is the body the route built
pub struct PreCallInput<'input, K> {
    pub data: JsonMap,
    pub request: &'input Parts,
    pub key: &'input K,
    pub route_type: RouteType,
    pub version: Option<&'input str>,
    pub model: Option<&'input str>,
    pub skip_guardrails: bool,
}

pub struct PreCallOutput {
    pub data: JsonMap,
    pub logging: LoggingState,
}

// routes hold the step as a trait object, so a test can swap in a fake
#[async_trait]
pub trait PreCall<K>: Send + Sync {
    async fn pre_call(&self, input: PreCallInput<'_, K>) -> Result<PreCallOutput, PreCallError>;
}

#[derive(Debug, Clone, Default)]
pub struct PreCallSettings {
    pub fallback_errors: FallbackErrors,
    pub pre_call: PreCallSection,
    pub overrides: CliOverrides,
    pub user_model: Option<String>,
    pub model_defaults: ModelDefaults,
}

pub struct PreCallStep<K: PreCallKey> {
    ports: PreCallPorts<K>,
    settings: PreCallSettings,
    loggers: Arc<dyn LoggerResolver>,
    // a bad pattern is a programming error, so the error waits here until the first call reports it
    redactor: Result<Redactor, RedactionError>,
}

fn internal(message: String) -> PreCallFailure {
    PreCallFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message,
        error_type: ProxyErrorTypes::InternalServerError.to_string(),
        param: None,
        code: ExceptionCode::Status(500),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

// a stage that fails mid-way reports the data as it stood when the stage was entered
fn held_error<T>(held: JsonMap, result: Result<T, PreCallFailure>) -> Result<T, PreCallError> {
    result.map_err(|failure| PreCallError {
        failure,
        data: held,
    })
}

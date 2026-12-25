use async_trait::async_trait;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use http::request::Parts;

use super::failure::PreCallError;
use super::route_type::RouteType;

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

// routes hold the step as a trait object, so a test can swap in a fake; it lives here so crates below ops can hold one
#[async_trait]
pub trait PreCall<K>: Send + Sync {
    async fn pre_call(&self, input: PreCallInput<'_, K>) -> Result<PreCallOutput, PreCallError>;
}

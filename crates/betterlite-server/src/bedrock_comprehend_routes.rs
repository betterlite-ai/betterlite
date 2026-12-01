use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::response::IntoResponse;
use axum::routing::{MethodFilter, on, post};
use betterlite_bedrock::embedding_call::Clock;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::settings::JsonValue;

use crate::bedrock_llm_route::{BedrockProcessor, BedrockRouter, CountTokensBackend};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;

use self::ports::{AwsCredentials, CallerFilterSettings};

mod bedrock;
mod body;
mod comprehend;
mod failure;
mod headers;
pub mod ports;
mod relay;
mod tests;

// LiteLLM's three decorators: the /bedrock catch-all over five methods and the two Comprehend Medical POSTs
pub const BEDROCK_ROUTE: &str = "/bedrock/{*endpoint}";
pub const COMPREHEND_OPERATION_ROUTE: &str = "/comprehendmedical/{operation}";
pub const COMPREHEND_SDK_ROUTE: &str = "/comprehendmedical";

// Everything the three routes read from outside, handed in once by the app that mounts them (B8607)
pub struct BedrockComprehendDeps<Failure: 'static> {
    pub processor: Arc<BedrockProcessor<'static, Arc<dyn BedrockRouter>, Failure>>,
    pub router: Option<Arc<dyn BedrockRouter>>,
    pub tokens: Arc<dyn CountTokensBackend>,
    pub routes: Arc<dyn PassThroughRoutes>,
    pub credentials: Arc<dyn AwsCredentials>,
    pub signing: Arc<AwsSigningExecutor>,
    pub clock: Arc<dyn Clock>,
    pub environment: Arc<dyn EnvironmentLookup>,
    pub general_settings: BTreeMap<String, JsonValue>,
    pub filters: CallerFilterSettings,
}

// the one router B8607 merges into the app: five methods on /bedrock, POST on both Comprehend paths
pub fn router<Failure>(deps: Arc<BedrockComprehendDeps<Failure>>) -> Router
where
    Failure: IntoResponse + Send + 'static,
{
    let bedrock_methods = MethodFilter::GET
        .or(MethodFilter::POST)
        .or(MethodFilter::PUT)
        .or(MethodFilter::DELETE)
        .or(MethodFilter::PATCH);
    Router::new()
        .route(
            BEDROCK_ROUTE,
            on(bedrock_methods, bedrock::bedrock_handler::<Failure>),
        )
        .route(
            COMPREHEND_OPERATION_ROUTE,
            post(comprehend::comprehend_handler::<Failure>),
        )
        .route(
            COMPREHEND_SDK_ROUTE,
            post(comprehend::comprehend_handler::<Failure>),
        )
        .with_state(deps)
}

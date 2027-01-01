use super::{Json, JsonObject, PreviewError, Request, transcode};
use betterlite_auth::{
    central_auth_checks::error::CentralChecksError, resolved_key::auth::UserAPIKeyAuth,
};
use betterlite_config::loader::ConfigError;
use tokio::task::JoinError;
// ast-grep-ignore: no-long-names - B1105 publishes the snapshot helper under this name
use betterlite_core::api::request_metadata_safety::snapshot::refresh_proxy_server_request_body_snapshot as refresh_body;
use betterlite_core::api::{
    request_metadata_safety::metadata::MetadataField,
    request_principal_metadata::{
        PrincipalFacts, error::RequestPrincipalMetadataError, principal::add_principal_metadata,
    },
    response_id_traversal::response_id::ResponseRewriteError,
};
use betterlite_error::{
    error::{ErrorClass, class_message},
    proxy_error_types::common::CommonProxyErrors,
};
use betterlite_router::tier_definitions::error::TierDefinitionsError;
use betterlite_router::{
    cache_cost_routing::PreRoutingResponse, strategy_registration::error::RegistrationError,
};
use betterlite_server_management::model_management::error::DependencyError;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Response {
    pub routed_model: String,
    pub routed_model_configured: bool,
    pub routing_decision: JsonObject,
}

#[derive(Debug, thiserror::Error)]
pub enum DecisionError {
    #[error(transparent)]
    Invalid(#[from] PreviewError),
    #[error(transparent)]
    Central(#[from] CentralChecksError),
    #[error("Invalid classifier settings")]
    Section(#[source] Box<ConfigError>, bool),
    #[error("Invalid router field")]
    Decode(#[from] serde_path_to_error::Error<serde_json::Error>),
    #[error("Invalid tier_model_configs")]
    Tier(#[source] ResponseRewriteError),
    #[error(transparent)]
    Defaults(#[from] TierDefinitionsError),
    #[error("String should have at least 1 character")]
    EmptyId,
    #[error("Saved auto router belongs to a different team")]
    Foreign,
    #[error("Saved deployment is not a complexity auto router")]
    WrongKind,
    #[error("{}", CommonProxyErrors::NoLlmRouter.as_str())]
    Missing,
    #[error(transparent)]
    Metadata(#[from] RequestPrincipalMetadataError),
    #[error("Could not read the preview caller")]
    Actor(#[source] ResponseRewriteError),
    #[error("Could not route this prompt: {0}")]
    Configuration(#[from] Box<RegistrationError>),
    #[error("Could not route this prompt: {}", class_message(.0))]
    Routing(Box<ErrorClass>),
    #[error("Could not route this prompt: {0}")]
    Messages(#[source] ResponseRewriteError),
    #[error("Could not route this prompt: invalid router settings")]
    Config(#[source] Box<ConfigError>),
    #[error("Router preview worker failed")]
    Worker(#[from] JoinError),
    #[error(
        "The router made no decision for this prompt. Check that at least one tier has a model."
    )]
    NoDecision,
    #[error(transparent)]
    Listing(#[from] Box<DependencyError>),
}

pub async fn preview<Route, Run, Visible>(
    request: &Request,
    actor: &UserAPIKeyAuth,
    route: Route,
    visible: Visible,
) -> Result<Response, DecisionError>
where
    Route: FnOnce(JsonObject) -> Run,
    Run: Future<Output = Result<Option<PreRoutingResponse>, DecisionError>>,
    Visible: Future<Output = Result<Vec<String>, DecisionError>>,
{
    let principal: PrincipalFacts = transcode(actor).map_err(DecisionError::Actor)?;
    let mut kwargs = request.body.clone();
    let _stripped = add_principal_metadata(&mut kwargs, MetadataField::Metadata, &principal)?;
    refresh_body(&mut kwargs, None, false);
    let response = route(kwargs).await?.ok_or(DecisionError::NoDecision)?;
    let decision = response.routing_decision.ok_or(DecisionError::NoDecision)?;
    Ok(Response {
        routed_model_configured: visible.await?.contains(&response.model),
        routed_model: response.model,
        routing_decision: decision,
    })
}

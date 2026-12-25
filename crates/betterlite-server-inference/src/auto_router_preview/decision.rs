use super::{Json, JsonObject, Request};
use betterlite_core::api::{
    request_metadata_safety::{
        metadata::MetadataField, snapshot::refresh_proxy_server_request_body_snapshot,
    },
    request_principal_metadata::{
        PrincipalFacts, error::RequestPrincipalMetadataError, principal::add_principal_metadata,
    },
};
use betterlite_router::{
    automatic_router_pipeline::complexity::{ComplexityCall, ComplexityPorts, decide},
    complexity_pipeline::{Observations, PipelineError},
    complexity_sessions::ports::SessionRequest,
    context_placement::request::OutOfBand,
    strategy_registration::complexity::ComplexityStrategy,
};
use betterlite_server_management::{
    member_router_writes::body::object, model_management::error::DependencyError,
};
use rand::{make_rng, rngs::StdRng};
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
    Metadata(#[from] RequestPrincipalMetadataError),
    #[error(transparent)]
    Messages(#[from] serde_json::Error),
    #[error("Could not route this prompt: {0}")]
    Routing(#[from] Box<PipelineError>),
    #[error(
        "The router made no decision for this prompt. Check that at least one tier has a model."
    )]
    NoDecision,
    #[error(transparent)]
    Listing(#[from] Box<DependencyError>),
}

impl Request {
    fn kwargs(&self, principal: &PrincipalFacts) -> Result<JsonObject, DecisionError> {
        let mut data = self.body.clone();
        data.insert(
            "proxy_server_request".to_owned(),
            Json::Object(JsonObject::new()),
        );
        let _stripped = add_principal_metadata(&mut data, MetadataField::Metadata, principal)?;
        refresh_proxy_server_request_body_snapshot(&mut data, None, false);
        Ok(data)
    }

    pub async fn preview<F>(
        &self,
        strategy: &ComplexityStrategy,
        mut ports: ComplexityPorts<'_>,
        principal: &PrincipalFacts,
        visible: F,
    ) -> Result<Response, DecisionError>
    where
        F: Future<Output = Result<Vec<String>, DependencyError>>,
    {
        let mut kwargs = self.kwargs(principal)?;
        let mut observations = Observations::default();
        observations.caller.metadata = object(kwargs.get("metadata")).cloned().unwrap_or_default();
        let messages: Vec<_> =
            serde_json::from_slice(&serde_json::to_vec(&kwargs.get("messages"))?)?;
        let request = SessionRequest {
            model: &self.router_name,
            request_kwargs: &mut kwargs,
            messages: Some(&messages),
            resolved: None,
            input: None,
            specific_deployment: false,
            compaction_pending: false,
            out_of_band: OutOfBand {
                instructions: None,
                system: self.body.get("system"),
                body_tools: self.body.get("tools"),
                request_tools: None,
            },
        };
        let call = ComplexityCall {
            request,
            observations: &observations,
            random: &mut make_rng::<StdRng>(),
        };
        ports.savings_baseline = None;
        let result = Box::pin(decide(strategy, &ports, call))
            .await
            .map_err(Box::new)?;
        let response = result.ok_or(DecisionError::NoDecision)?.response;
        let decision = response.routing_decision.ok_or(DecisionError::NoDecision)?;
        Ok(Response {
            routed_model_configured: visible.await.map_err(Box::new)?.contains(&response.model),
            routed_model: response.model,
            routing_decision: decision,
        })
    }
}

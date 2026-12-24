use std::sync::Arc;

use async_trait::async_trait;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::io_token_reservations::error::IoPreCallError;
use betterlite_router::model_rate_limits::error::{ModelRateLimitError, RateLimitExceeded};
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::static_eligibility::optional::{DeploymentPreCallCheck, PreCallError};
use betterlite_tokenizer::reservation::RequestBody;

use super::RouterServices;

mod tests;

// the prompt inputs and token caps the io token estimate reads; it counts whatever it is given, so the set stays exact
const ESTIMATED_FIELDS: [&str; 6] = [
    "prompt",
    "input",
    "messages",
    "max_tokens",
    "max_output_tokens",
    "max_completion_tokens",
];

// ModelRateLimitingCheck among the router's pre-call checks; it reads the services on every call, so a runtime toggle reaches it
pub struct ModelRateLimitPreCall {
    pub services: Arc<RouterServices>,
}

#[async_trait]
impl DeploymentPreCallCheck for ModelRateLimitPreCall {
    fn check(&self, deployment: &DeploymentSpec, _request: &JsonMap) -> Result<(), PreCallError> {
        let Some(limits) = self.services.model_rate_limits() else {
            return Ok(());
        };
        refusal(deployment, &limits.pre_call_check(deployment))
    }

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        request: &JsonMap,
    ) -> Result<(), PreCallError> {
        let Some(limits) = self.services.model_rate_limits() else {
            return Ok(());
        };
        let mut body = RequestBody::new();
        for field in ESTIMATED_FIELDS {
            if let Some(value) = request.get(field) {
                body.insert(field.to_owned(), value.clone());
            }
        }
        let checked = limits.async_pre_call_check(deployment, &mut body).await;
        refusal(deployment, &checked)
    }
}

// pre_call_check raises a rate limit and returns the deployment for every other failure it cannot read
fn refusal(
    deployment: &DeploymentSpec,
    checked: &Result<(), ModelRateLimitError>,
) -> Result<(), PreCallError> {
    match checked {
        Err(
            ModelRateLimitError::Exceeded(_)
            | ModelRateLimitError::IoToken(IoPreCallError::RateLimit(_)),
        ) => Err(PreCallError::RateLimited {
            deployment_id: deployment.id().unwrap_or_default().to_owned(),
            status: RateLimitExceeded::STATUS_CODE,
        }),
        Ok(())
        | Err(
            ModelRateLimitError::Limit { .. }
            | ModelRateLimitError::IoToken(IoPreCallError::OutputCap { .. }),
        ) => Ok(()),
    }
}

use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::seams::HookPorts;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::pre_routing_registry::support::Offline;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::semantic_router::service::AutoRouter;
use betterlite_router::strategy_registration::complexity::ComplexityStrategy;
use betterlite_server_inference::auto_router_access::fixtures::scenario::input::{
    FailureInput, Scenario,
};
use betterlite_server_inference::auto_router_access::fixtures::scenario::outcome::Outcome;
use betterlite_server_inference::auto_router_access::fixtures::scenario::run::run_scenario;
use betterlite_server_management::member_router_writes::fixtures::scenario::input::TeamInput;

// the gateway side of one hook call as Router(model_list=...) answers it: no plugins, no compression, no database
#[derive(Default)]
pub(super) struct HelperPorts {
    // the HTTPException status the member check raised, which the hook carries as a refusal
    pub(super) refused: Mutex<Option<u16>>,
}

fn refusal(message: String) -> ErrorClass {
    ErrorClass::BadRequest(Box::new(ResponseDetails::for_provider(
        message, None, "litellm",
    )))
}

#[async_trait]
impl HookPorts<Offline> for HelperPorts {
    async fn run_plugins(&self, _model: &str, _call: &mut HookCall<'_>) -> Result<(), ErrorClass> {
        Ok(())
    }

    // authorize_member_auto_router_inference, which refuses a member router's anonymous caller before any read
    async fn authorize(
        &self,
        marker: Option<&DeploymentSpec>,
        request_kwargs: &JsonMap,
    ) -> Result<(), ErrorClass> {
        let scenario = Scenario {
            request_kwargs: request_kwargs.clone(),
            deployment: marker.map(DeploymentSpec::to_json),
            team: TeamInput::default(),
            membership: None,
            organization: None,
            project: None,
            catalog: Vec::new(),
            failure: FailureInput::None,
            database: false,
        };
        let (status, message) = match run_scenario(&scenario).await {
            Ok(Outcome::Ok) => return Ok(()),
            Ok(Outcome::Failed { error }) => (error.status, error.message),
            Err(error) => (500, error.to_string()),
        };
        *self.refused.lock().unwrap_or_else(PoisonError::into_inner) = Some(status);
        Err(refusal(message))
    }

    async fn routing_messages(
        &self,
        _model: &str,
        _call: &HookCall<'_>,
    ) -> Result<Option<Vec<Message>>, ErrorClass> {
        Ok(None)
    }

    // the cases route quality routers only, whose answers need no provider call
    async fn semantic(
        &self,
        _router: &AutoRouter<Offline>,
        call: HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass> {
        Err(refusal(format!("{} is a semantic router", call.model)))
    }

    async fn complexity(
        &self,
        strategy: &ComplexityStrategy,
        _call: HookCall<'_>,
    ) -> Result<Option<PreRoutingResponse>, ErrorClass> {
        Err(refusal(format!(
            "{} is a complexity router",
            strategy.model_name
        )))
    }
}

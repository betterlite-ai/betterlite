use std::sync::{Arc, Mutex};

use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_generic::RouterGeneric;
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;

use super::direct::SkillDirect;
use super::{SkillCall, SkillProcessor};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::RouteCallError;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_routing::agents::AgentRoute;
use crate::app::inference::router_routing::completion::CompletionCall;
use crate::app::inference::router_routing::user_config::user_config_router;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::{MessagesCallParts, MessagesCallSteps};
use crate::proxy_logging::state::route_hooks::during_call_hook;
use crate::state::shared::Shared;

pub(super) type Routing = fn(
    AgentRoute,
    &Shared,
    &'static str,
    Arc<RouterGeneric>,
    Option<CompletionCall>,
) -> Option<Arc<dyn MessagesRouting>>;

pub(super) struct Routed<'step> {
    pub(super) base: Option<JsonValue>,
    pub(super) logging: &'step Arc<Mutex<LoggingState>>,
    pub(super) calls: &'step RouterCalls,
}

impl Routed<'_> {
    fn steps(self, processor: &SkillProcessor, call: &SkillCall<'_>) -> MessagesCallSteps {
        let shared = &processor.state.shared;
        let route_type = <&'static str>::from(call.operation.route_type());
        let dispatch: Arc<dyn MessagesDispatch> = Arc::new(SkillDirect {
            calls: Arc::clone(&processor.calls),
            state: Arc::clone(&processor.state),
            operation: call.operation,
            base: self.base,
            uploads: Arc::clone(&self.calls.uploads),
            logging: Arc::clone(self.logging),
            metadata: processor.metadata.clone(),
        });
        let agents = AgentRoute {
            services: processor.state.jwt_team_authorization.agents.clone(),
            key: Some(call.key.clone()),
            bridge: Arc::clone(&dispatch),
        };
        let generic = Arc::clone(&self.calls.generic);
        MessagesCallSteps::new(
            route_type,
            MessagesCallParts {
                dispatch,
                routing: (processor.routing)(agents, shared, route_type, generic, None),
                read_through: processor.state.model_read_through.read_through.clone(),
                mock: processor.state.config.sections.mock_testing_params,
                user_model: shared.cli.user_model.clone(),
                user_config: user_config_router(&processor.state, Some(Arc::new(call.key.clone()))),
            },
        )
    }

    pub(super) async fn call_steps(
        self,
        processor: &SkillProcessor,
        call: &SkillCall<'_>,
        data: &mut JsonMap,
    ) -> Result<MessagesOutcome, LlmApiFailure> {
        let route_type = <&'static str>::from(call.operation.route_type());
        let logging = self.logging;
        let steps = self.steps(processor, call);
        let stepped = steps
            .call(data.clone(), auth_is_proxy_admin(call.key), Some(logging))
            .map_err(|error| LlmApiFailure::from(RouteCallError { route_type, error }));
        let during = during_call_hook(
            &processor.state.shared.proxy_logging,
            data,
            call.key,
            call.operation.hook_call_type(),
        )
        .map_err(LlmApiFailure::from);
        let ((), outcome) = try_join(Box::pin(during), Box::pin(stepped)).await?;
        Ok(outcome)
    }
}

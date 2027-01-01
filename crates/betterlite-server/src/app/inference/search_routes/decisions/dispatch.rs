use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_server_ops::decisions_routes::state::{
    DecisionDispatch, DecisionRoute, DispatchAnswer, DispatchInput,
};
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;

use super::failures::{Caught, answered};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::llm_api_exception::convert::{Raised, RouteCallError};
use crate::api::response_tail::header_view;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::decisions::ServerDecisions;
use crate::app::inference::router_calls::decisions::executors::{DecisionCall, DecisionsExecutor};
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::router_routing::user_config::user_config_router;
use crate::app::inference::router_routing::{router_routing, take_hidden_params};
use crate::app::inference::search_routes::refusal;
use crate::app::inference::user_router::{UserRouterSource, take_user_config};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::steps::shared_steps;
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::proxy_logging::state::route_hooks::during_call_hook;

// route_request for adecisions and asystemone, gathered with the during-call hook, over the router once one is installed
pub(super) struct RouterDecisions {
    pub(super) users: Arc<UserRouterSource>,
    pub(super) generic: Arc<RouterGeneric>,
    pub(super) decisions: Arc<ServerDecisions>,
}

#[async_trait]
impl DecisionDispatch for RouterDecisions {
    async fn dispatch(
        &self,
        mut input: DispatchInput<'_>,
    ) -> Result<DispatchAnswer, Box<Response>> {
        // self.data as the failing step held it, which the exception handler reports
        let mut held = JsonMap::new();
        match Box::pin(self.attempt(&mut input, &mut held)).await {
            Ok(answer) => Ok(answer),
            Err(failure) => {
                let caught = Caught {
                    key: input.key,
                    data: held,
                    logging: Some(input.logging.as_ref()),
                    request: input.request,
                    failure,
                };
                Err(Box::new(answered(&self.users.state, caught).await))
            }
        }
    }
}

impl RouterDecisions {
    // gather(during_call_hook, route_request) over self.data: the first failure ends both, and what the hook writes stays on the data
    async fn attempt(
        &self,
        input: &mut DispatchInput<'_>,
        held: &mut JsonMap,
    ) -> Result<DispatchAnswer, LlmApiFailure> {
        let route_type = <&'static str>::from(input.route.call_type());
        *held = converted(&*input.data).map_err(|class| unconverted(route_type, &class))?;
        let routed = self.route(input, route_type);
        let call_type = HookCallType::Known(input.route.call_type());
        let proxy_logging = &self.users.state.shared.proxy_logging;
        let during = during_call_hook(proxy_logging, &mut *held, input.key, call_type)
            .map_err(LlmApiFailure::from);
        let ((), outcome) = try_join(Box::pin(during), Box::pin(routed)).await?;
        *input.data = converted(&*held).map_err(|class| unconverted(route_type, &class))?;
        call_answer(outcome, input.logging, route_type)
    }

    async fn route(
        &self,
        input: &DispatchInput<'_>,
        route_type: &'static str,
    ) -> Result<MessagesOutcome, LlmApiFailure> {
        let failed = |error| LlmApiFailure::from(RouteCallError { route_type, error });
        let decode = |class: ErrorClass| unconverted(route_type, &class);
        let mut args = input.data.clone();
        let config = take_user_config(&mut args);
        let data = converted(args).map_err(decode)?;
        let Some(document) = config else {
            let steps = self.steps(input.route, Arc::clone(input.logging));
            return steps
                .call(data, auth_is_proxy_admin(input.key), None)
                .await
                .map_err(failed);
        };
        let mock = self.users.state.config.sections.mock_testing_params;
        let checked = shared_steps(route_type, &data, mock.allowed)
            .map_err(MessagesCallError::from)
            .map_err(failed)?;
        let user = self.users.build_for_call(document).await.map_err(refusal)?;
        let request = user_request(input, route_type, checked)
            .map_err(generic_failure)
            .map_err(failed)?;
        let engine = &user.calls.call_types.generic;
        let outcome = engine
            .dispatch(request)
            .await
            .map_err(generic_failure)
            .map_err(failed)?;
        let GenericOutcome::Json(Json::Object(mut fields)) = outcome else {
            return Err(decode(plain_error("expected a decisions object")));
        };
        let hidden = take_hidden_params(&mut fields);
        Ok(MessagesOutcome::Message {
            body: converted(fields).map_err(decode)?,
            hidden: converted(hidden).map_err(decode)?,
        })
    }

    // route_request's branches for the route: the router once one is installed, else litellm.adecisions or litellm.asystemone itself
    fn steps(&self, route: DecisionRoute, logging: Arc<Mutex<LoggingState>>) -> MessagesCallSteps {
        let route_type = <&'static str>::from(route.call_type());
        let shared = &self.users.state.shared;
        // LiteLLM's llm_router is None until a router is installed
        let routing = shared.router_views.current().is_some().then(|| {
            router_routing(
                route_type,
                Arc::clone(&shared.router),
                Arc::clone(&self.generic),
            )
        });
        let kind = match route {
            DecisionRoute::Decisions => DecisionCall::Decisions,
            DecisionRoute::SystemOne => DecisionCall::SystemOne,
        };
        let executor = DecisionsExecutor {
            decisions: Arc::clone(&self.decisions),
            kind,
        };
        MessagesCallSteps::new(
            route_type,
            MessagesCallParts {
                dispatch: Arc::new(DirectDecisions { executor, logging }),
                routing,
                read_through: None,
                mock: self.users.state.config.sections.mock_testing_params,
                // both decisions routes pass no user_model, so without a router only api_key, api_base or router_settings_override reach the call
                user_model: None,
                user_config: user_config_router(&self.users.state, None),
            },
        )
    }
}

// Match the factory's argument binding while keeping the caller outside the provider arguments.
fn user_request(
    input: &DispatchInput<'_>,
    route_type: &str,
    checked: JsonMap,
) -> Result<GenericRequest, GenericError> {
    let mut args: RequestMap = converted(checked)?;
    let provider = "custom_llm_provider";
    if !matches!(
        args.shift_remove(provider),
        None | Some(Json::Null | Json::Text(_))
    ) {
        return Err(GenericError::from(FailureCause::Argument {
            key: provider.to_owned(),
            expected: "a string",
        }));
    }
    args.shift_remove("client");
    Ok(GenericRequest {
        call_type: route_type.to_owned(),
        args,
        caller: Some(Arc::new(input.key.clone())),
        logging: None,
    })
}

// the routed reply as the route sends it, with get_custom_headers' view of the logging object the call was lent
fn call_answer(
    outcome: MessagesOutcome,
    logging: &Mutex<LoggingState>,
    route_type: &'static str,
) -> Result<DispatchAnswer, LlmApiFailure> {
    let MessagesOutcome::Message { body, hidden } = outcome else {
        let message = format!("the {route_type} call answered a stream");
        return Err(unconverted(route_type, &plain_error(&message)));
    };
    let logged =
        header_view(&logging.lock().unwrap_or_else(PoisonError::into_inner)).map_err(|error| {
            LlmApiFailure::from(Raised {
                status: None,
                message: error.to_string(),
            })
        })?;
    let response = converted(body).map_err(|class| unconverted(route_type, &class))?;
    Ok(DispatchAnswer {
        response: Json::Object(response),
        hidden_params: hidden,
        logging: Some(logged),
    })
}

// a body that does not cross between the JSON types fails as route_request's own exception would
fn unconverted(route_type: &'static str, class: &ErrorClass) -> LlmApiFailure {
    LlmApiFailure::from(RouteCallError {
        route_type,
        error: class_failure(class),
    })
}

// litellm.adecisions(**data) or litellm.asystemone(**data) on route_request's direct branches, with the pre-call logging object lent to the call
struct DirectDecisions {
    executor: DecisionsExecutor,
    logging: Arc<Mutex<LoggingState>>,
}

#[async_trait]
impl MessagesDispatch for DirectDecisions {
    // the call holds the route's own logging state, so the route passes it no pre-call state
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let failed = |class: ErrorClass| class_failure(&class);
        let args: RequestMap = converted(data).map_err(failed)?;
        let reply = Box::pin(self.executor.reply(args, Some(self.logging.as_ref())))
            .await
            .map_err(generic_failure)?;
        Ok(MessagesOutcome::Message {
            body: converted(reply.body).map_err(failed)?,
            hidden: converted(reply.hidden).map_err(failed)?,
        })
    }
}

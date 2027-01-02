pub(crate) mod user_call;

use std::sync::{Arc, Mutex, PoisonError};

use crate::api::anthropic_messages_routes::restamp::override_model;
use crate::api::response_tail::{header_cost, header_input, header_view};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersError, KeyHeaderView};
use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::routing_timeouts::seconds::COMPLETION_FALLBACK;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AsyncAnswer;
use betterlite_sdk::router_single_calls::support::JsonStream;
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use opentelemetry::{Context, context::FutureExt as _};

use super::completion::completion_outcome;
use super::failure::generic_failure;
use super::user_config::user_config_router;
use super::{
    AgentRoute, AttemptScope, Json, JsonMap, LoggingHandle, LoggingState, RequestMap,
    RouterRouting, RouterTarget, RouterViews, SPECIFIC_DEPLOYMENT, class_failure, converted,
    plain_error, routed,
};
use crate::app::inference::router_calls::text_executors::{COMPLETION, EMBEDDING, intake_fields};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::proxy_router::handle::RouterHandle;
use crate::route_read_through::ModelReadThrough;
use crate::routes::chat::call_hooks::{CallFailure, Hooked};
use crate::routes::embeddings::routed::admit;
use crate::state::ServerState;

type Outcome = Result<MessagesOutcome, MessagesCallError>;

// An attempt inherits the original prompt shape and the request logging identity.
pub(crate) struct Intake {
    pub(crate) data: JsonMap,
    pub(crate) logging: Arc<Mutex<LoggingState>>,
    pub(crate) id: String,
}

// the router whose catalog the embedding step resolves the selected deployment id against
pub(crate) struct RoutedOn(pub(crate) Arc<RouterHandle>);

pub(super) struct Single {
    calls: Arc<RouterSingleCalls>,
    // the router the call runs on: the proxy's, or a user_config request's own
    router: Arc<RouterHandle>,
    state: Arc<ServerState>,
    executor: Arc<dyn GenericCallExecutor>,
    route: &'static str,
    scope: AttemptScope,
}

#[async_trait]
impl MessagesDispatch for Single {
    async fn dispatch(
        &self,
        mut data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Outcome {
        let global = self.state.config.sections.routing_timeouts.global;
        direct_timeout(self.route, &mut data, global);
        let request = GenericRequest {
            call_type: self.route.to_owned(),
            args: converted(data).map_err(|error| class_failure(&error))?,
            logging: self.scope.logging.clone(),
            caller: self.scope.caller.clone(),
        };
        let outcome = self.executor.call(request).await.map_err(generic_failure)?;
        if let GenericOutcome::Stream(stream) = outcome {
            let answer = AsyncAnswer::Stream(Box::new(JsonStream(stream)));
            let tracker = &self.state.shared.http.tracker;
            return completion_outcome(answer, tracker, &self.state.redactor);
        }
        routed(outcome)
    }
}

// chat and text_completion go through CompletionTimeout.resolve, which takes the global only when a config or REQUEST_TIMEOUT set it; embedding's own timeout defaults to 600
pub(crate) fn direct_timeout(route: &str, data: &mut JsonMap, global: RequestTimeout) {
    if data.get("timeout").is_some_and(|value| !value.is_null()) {
        return;
    }
    let given = data.get("request_timeout").filter(|value| !value.is_null());
    let configured = global.explicitly_set.then_some(global.seconds);
    let seconds = match route {
        COMPLETION | "acompletion" => given
            .cloned()
            .unwrap_or_else(|| JsonValue::from(configured.unwrap_or(COMPLETION_FALLBACK.0))),
        EMBEDDING => JsonValue::from(COMPLETION_FALLBACK.0),
        _ => return,
    };
    data.insert("timeout".to_owned(), seconds);
}

pub(crate) async fn invoke(
    state: &Arc<ServerState>,
    route: &'static str,
    step: &mut Hooked,
    id: &str,
    read_through: Option<Arc<dyn ModelReadThrough>>,
) -> Result<MessagesOutcome, CallFailure<MessagesCallError>> {
    let calls = router_calls(state)
        .map_err(|error| CallFailure::Call(class_failure(&plain_error(&error.to_string()))))?;
    let clock = Arc::clone(&calls.completion.parts.clock);
    let scope = AttemptScope {
        logging: Some(LoggingHandle {
            state: Arc::clone(&step.logging),
            correlation: Arc::default(),
            deferred: Arc::default(),
        }),
        caller: Some(Arc::new(step.hooks.key.clone())),
    };
    let ports = parts(state, route, calls, scope, read_through).map_err(CallFailure::Call)?;
    let steps = MessagesCallSteps::new(route, ports);
    let mut data = intake_fields(&step.data, route);
    // data.pop("user_config") runs before the router call, so the provider parameters never carry it
    data.remove("user_config");
    let context = Context::current_with_value(Intake {
        id: id.to_owned(),
        data,
        logging: Arc::clone(&step.logging),
    });
    let call = steps.call(
        step.data.clone(),
        auth_is_proxy_admin(&step.hooks.key),
        Some(&step.logging),
    );
    let timed = async {
        let answer = call.with_context(context).await;
        step.answered_at = clock.now();
        answer
    };
    step.hooks.during(&mut step.data, id, Box::pin(timed)).await
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HeaderError {
    #[error("{0}")]
    Key(#[from] CustomHeadersError),
    #[error("{0}")]
    Logging(#[from] ResponseRewriteError),
}

pub(crate) fn headers(
    state: &ServerState,
    step: &Hooked,
    id: &str,
    hidden: &JsonMap,
) -> Result<HeaderMap, HeaderError> {
    let key = KeyHeaderView::from_key(&step.hooks.key)?;
    let cost = header_cost(hidden, &step.data);
    let mut input = header_input(key, Some(id), hidden, &step.data, cost);
    input.version = Some(env!("CARGO_PKG_VERSION").to_owned());
    let view = header_view(&step.logging.lock().unwrap_or_else(PoisonError::into_inner));
    input.logging = Some(view?);
    let timing = state.config.sections.detailed_timing;
    Ok(custom_headers(&input, timing))
}

fn parts(
    state: &Arc<ServerState>,
    route: &'static str,
    calls: RouterCalls,
    scope: AttemptScope,
    read_through: Option<Arc<dyn ModelReadThrough>>,
) -> Result<MessagesCallParts, MessagesCallError> {
    let registry = &calls.call_types.executors;
    let executor = registry.executor(route).map_err(generic_failure)?;
    let direct = Arc::new(Single {
        calls: calls.single,
        router: Arc::clone(&state.shared.router),
        state: Arc::clone(state),
        executor,
        route,
        scope,
    });
    let routing: Arc<dyn MessagesRouting> = Arc::new(RouterRouting {
        route_type: route,
        views: RouterViews {
            handle: Arc::clone(&state.shared.router),
        },
        target: RouterTarget::Generic(calls.generic),
        completion: None,
        agents: Some(AgentRoute {
            services: state.jwt_team_authorization.agents.clone(),
            key: direct.scope.caller.as_deref().cloned(),
            bridge: Arc::<Single>::clone(&direct),
        }),
        single: Some(Arc::clone(&direct)),
    });
    let user_config = user_config_router(state, direct.scope.caller.clone());
    Ok(MessagesCallParts {
        dispatch: direct,
        routing: (state.shared.router.get().is_some() || read_through.is_some()).then_some(routing),
        read_through,
        mock: state.config.sections.mock_testing_params,
        user_model: state.shared.cli.user_model.clone(),
        user_config,
    })
}

impl Single {
    pub(super) async fn call(&self, data: JsonMap, specific: bool) -> Outcome {
        if self.router.get().is_none() {
            return self.dispatch(data, None).await;
        }
        self.routed(data, specific).await
    }

    async fn routed(&self, data: JsonMap, specific: bool) -> Outcome {
        let mut args: RequestMap = converted(data).map_err(|error| class_failure(&error))?;
        let model = text_of(&args, "model").ok_or(MessagesCallError::MissingModel)?;
        if specific {
            args.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Text(model.clone()));
        }
        let prompt;
        let call = match self.route {
            COMPLETION => {
                prompt = match args.shift_remove("prompt") {
                    Some(Json::Text(text)) => text,
                    Some(Json::List(values)) => serde_json::to_string(&values)
                        .map_err(|error| class_failure(&plain_error(&error.to_string())))?,
                    None | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_)) => {
                        return Err(class_failure(&plain_error("a prompt is required")));
                    }
                };
                AsyncCall::TextCompletion(&prompt)
            }
            EMBEDDING => {
                let caller = self.scope.caller.as_deref();
                admit(&self.state, &self.router, caller, &model, &mut args)?;
                AsyncCall::Embedding(args.shift_remove("input").unwrap_or(Json::Null))
            }
            _ => return Err(class_failure(&plain_error("unsupported single call"))),
        };
        let on = Context::current_with_value(RoutedOn(Arc::clone(&self.router)));
        let attempt = self
            .calls
            .async_call(&model, call, args, &self.scope)
            .with_context(on);
        let answer = Box::pin(attempt).await.map_err(generic_failure)?;
        let tracker = &self.state.shared.http.tracker;
        let mut outcome = completion_outcome(answer, tracker, &self.state.redactor)?;
        // Only a routed answer can trust the group in the attempt metadata.
        let hidden = outcome.hidden_mut();
        if let Some(group) = hidden.get("model_group").cloned()
            && let Some(JsonValue::Object(headers)) = hidden.get_mut("additional_headers")
        {
            headers.insert("x-litellm-model-group".to_owned(), group);
        }
        Ok(outcome)
    }
}

// Bare handlers have only a static list, with no live router to run a selection or retry a refresh.
pub(crate) async fn unrouted<'rows>(
    rows: &'rows [ChatDeployment],
    model: Option<&str>,
    read_through: Option<&dyn ModelReadThrough>,
    route: &'static str,
) -> Result<&'rows ChatDeployment, ProxyModelNotFoundError> {
    if let Some(name) = model
        && let Some(row) = rows.iter().find(|row| row.model_group == name)
    {
        return Ok(row);
    }
    if let Some((name, port)) = model.filter(|v| !v.is_empty()).zip(read_through) {
        let _refreshed = port.attempt_model(name).await;
    }
    let endpoint = route_endpoint(route).unwrap_or(route);
    let missing = model.unwrap_or("None");
    Err(ProxyModelNotFoundError::new(endpoint, missing, true))
}

pub(crate) struct ModelName<'call>(pub(crate) &'call JsonMap, pub(crate) &'call JsonMap);

impl ModelName<'_> {
    pub(crate) fn apply(model: Option<Self>, mut body: JsonValue, data: &JsonMap) -> JsonValue {
        if let (Some(Self(hidden, client)), Some(fields)) = (model, body.as_object_mut()) {
            let name = client.get("model").and_then(JsonValue::as_str);
            override_model(fields, hidden, data, name);
        }
        body
    }
}

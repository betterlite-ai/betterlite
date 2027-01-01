use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope, RouterStream};
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use futures_util::{StreamExt as _, stream};
use opentelemetry::{Context, context::FutureExt as _};

use super::failure::{class_failure, generic_failure, stream_failure};
use super::{
    RouterRouting, RouterTarget, RouterViews, SPECIFIC_DEPLOYMENT, SharedSource, StreamItem,
    converted, routed,
};
use crate::app::inference::router_calls::text_executors::{COMPLETION, EMBEDDING};
use crate::app::inference::router_calls::{RouterCalls, router_calls};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::route_read_through::ModelReadThrough;
use crate::routes::chat::call_hooks::{CallFailure, Hooked};
use crate::state::ServerState;
use crate::stream_chunks::{ChunkKind, StreamChunk};

type Outcome = Result<MessagesOutcome, MessagesCallError>;

// Keep provider inputs separate from credentials the router merges into the argument map.
pub(crate) struct Intake {
    pub(crate) fields: JsonMap,
    pub(crate) logging: Arc<Mutex<LoggingState>>,
    pub(crate) id: String,
}

pub(super) struct Single {
    calls: Arc<RouterSingleCalls>,
    scope: AttemptScope,
}

struct Direct {
    executor: Arc<dyn GenericCallExecutor>,
    route: &'static str,
    scope: AttemptScope,
}

#[async_trait]
impl MessagesDispatch for Direct {
    async fn dispatch(&self, data: JsonMap, _logging: Option<Arc<Mutex<LoggingState>>>) -> Outcome {
        let request = GenericRequest {
            call_type: self.route.to_owned(),
            args: converted(data).map_err(|error| class_failure(&error))?,
            logging: self.scope.logging.clone(),
            caller: self.scope.caller.clone(),
        };
        let outcome = self.executor.call(request).await.map_err(generic_failure)?;
        routed(outcome)
    }
}

pub(crate) async fn invoke(
    state: &Arc<ServerState>,
    route: &'static str,
    step: &mut Hooked,
    intake: Intake,
    read_through: Option<Arc<dyn ModelReadThrough>>,
) -> Result<MessagesOutcome, CallFailure<MessagesCallError>> {
    let calls = router_calls(state)
        .map_err(|error| CallFailure::Call(class_failure(&plain_error(&error.to_string()))))?;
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
    let id = intake.id.clone();
    let context = Context::current_with_value(intake);
    let call = steps.call(
        step.data.clone(),
        auth_is_proxy_admin(&step.hooks.key),
        Some(&step.logging),
    );
    step.hooks
        .during(&mut step.data, &id, Box::pin(call.with_context(context)))
        .await
}

fn parts(
    state: &ServerState,
    route: &'static str,
    calls: RouterCalls,
    scope: AttemptScope,
    read_through: Option<Arc<dyn ModelReadThrough>>,
) -> Result<MessagesCallParts, MessagesCallError> {
    let dispatch = Arc::new(Direct {
        executor: calls
            .text
            .ok_or_else(|| class_failure(&plain_error("missing text executor")))?,
        route,
        scope: scope.clone(),
    });
    let handle = &state.shared.router;
    let routing = handle.get().map(|_| -> Arc<dyn MessagesRouting> {
        Arc::new(RouterRouting {
            route_type: route,
            views: RouterViews {
                handle: Arc::clone(handle),
            },
            target: RouterTarget::Generic(calls.generic),
            completion: None,
            agents: None,
            single: Some(Single {
                calls: calls.single,
                scope,
            }),
        })
    });
    Ok(MessagesCallParts {
        dispatch,
        routing,
        read_through,
        mock: state.config.sections.mock_testing_params,
        user_model: None,
    })
}

impl Single {
    pub(super) async fn call(&self, route: &str, mut args: RequestMap, specific: bool) -> Outcome {
        let model = text_of(&args, "model").ok_or(MessagesCallError::MissingModel)?;
        if specific {
            args.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Text(model.clone()));
        }
        let prompt;
        let call = match route {
            COMPLETION => {
                prompt = match args.shift_remove("prompt") {
                    Some(Json::Text(text)) => text,
                    Some(Json::List(values)) => serde_json::to_string(&values)
                        .map_err(|error| class_failure(&plain_error(&error.to_string())))?,
                    _ => return Err(class_failure(&plain_error("a prompt is required"))),
                };
                AsyncCall::TextCompletion(&prompt)
            }
            EMBEDDING => AsyncCall::Embedding(args.shift_remove("input").unwrap_or(Json::Null)),
            _ => return Err(class_failure(&plain_error("unsupported single call"))),
        };
        let result = Box::pin(self.calls.async_call(&model, call, args, &self.scope)).await;
        match result {
            Ok(AsyncAnswer::Response(body)) => routed(GenericOutcome::Json(*body)),
            Ok(AsyncAnswer::Stream(reader)) => streamed(reader),
            Err(error) => {
                let mut failure = generic_failure(error);
                if let MessagesCallError::Call(call) = &mut failure
                    && call.cooldown.is_some()
                {
                    call.status = Some(429);
                }
                Err(failure)
            }
        }
    }
}

fn streamed(reader: Box<dyn RouterStream>) -> Outcome {
    let hidden = converted(reader.hidden_params()).map_err(|error| class_failure(&error))?;
    let items = stream::unfold(Some(reader), |pending| async move {
        let mut current = pending?;
        match current.next_chunk().await {
            Ok(Some(Json::Object(body))) => Some((
                Ok(StreamItem::Chunk(StreamChunk {
                    body,
                    kind: ChunkKind::ModelStream,
                    hidden: RequestMap::new(),
                })),
                Some(current),
            )),
            Ok(None) => {
                current.close().await;
                None
            }
            Ok(Some(_)) => Some((
                Err(stream_failure("expected a completion chunk".to_owned())),
                None,
            )),
            Err(error) => Some((Err(stream_failure(error.to_string())), None)),
        }
    })
    .boxed();
    Ok(MessagesOutcome::Stream {
        source: SharedSource {
            items,
            snapshot: None,
            buffered: None,
        },
        hidden,
    })
}

use futures_util::StreamExt as _;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::bridge::StampedResponse;
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};
use betterlite_sdk::router_completion::types::AttemptScope;
use chrono::Utc;
use opentelemetry::{Context, context::FutureExt as _};

use super::answer::{CalledRequest, RequestLog};
use super::attempt::{Attempts, Kept, Shape, events::RoutedSource};
use super::blocked::hook_answer;
use super::failed::{CreateExit, FailedCreate};
use super::handler::{CreateState, Planned};
use crate::api::responses_read_routes::error::internal;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::router_routing::{responses_routing, routed, user_responses};
use crate::app::inference::sdk_hooks::{SdkHooks, responses::CALL_TYPE};
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::pre_call::step_port::PreCallOutput;
use crate::routes::chat::call_hooks::{CallFailure, Hooked};
use crate::state::ServerState;

struct Direct {
    executor: Arc<dyn GenericCallExecutor>,
    scope: AttemptScope,
}

#[async_trait]
impl MessagesDispatch for Direct {
    async fn dispatch(
        &self,
        mut data: Object,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        // Only a router pick may identify a startup row.
        data.remove("model_info");
        let request = GenericRequest {
            call_type: CALL_TYPE.to_owned(),
            args: converted(data).map_err(|class| class_failure(&class))?,
            logging: self.scope.logging.clone(),
            caller: self.scope.caller.clone(),
        };
        let outcome = self.executor.call(request).await.map_err(generic_failure)?;
        routed(outcome)
    }
}

fn steps(
    server: &Arc<ServerState>,
    hooked: &Hooked,
) -> Result<(MessagesCallSteps, AttemptScope), Box<Response>> {
    let calls = router_calls(server).map_err(|error| Box::new(internal(&error.to_string())))?;
    let scope = AttemptScope {
        caller: Some(Arc::new(hooked.hooks.key.clone())),
        logging: Some(LoggingHandle {
            state: Arc::clone(&hooked.logging),
            correlation: Arc::default(),
            deferred: Arc::default(),
        }),
    };
    let shared = &server.shared;
    let table = calls.call_types;
    let executor = table
        .executors
        .executor(CALL_TYPE)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    let read_through = server.model_read_through.read_through.clone();
    let direct = hooked.data.contains_key("api_key") || hooked.data.contains_key("api_base");
    let routing = (shared.router_views.current().is_some() || read_through.is_some() && !direct)
        .then(|| responses_routing(Arc::clone(&shared.router), table, scope.clone()));
    let parts = MessagesCallParts {
        dispatch: Arc::new(Direct {
            executor,
            scope: scope.clone(),
        }),
        routing,
        read_through,
        mock: server.config.sections.mock_testing_params,
        user_model: None,
    };
    Ok((MessagesCallSteps::new(CALL_TYPE, parts), scope))
}

type Served = Result<(ResponsesResult, CalledRequest, Object), Box<Response>>;

pub(super) async fn call(planned: Planned, prepared: PreCallOutput, state: &CreateState) -> Served {
    let Planned {
        exit,
        hooks,
        failure,
    } = planned;
    let (id, mut hooked) = hooks.attach(prepared);
    let attempts = attempts_for(state, &failure)?;
    let streaming = hooked.data.get("stream").and_then(JsonValue::as_bool) == Some(true);
    exit.defer_for_guardrails(&hooked.logging, streaming).await;
    let outcome = invoke(&mut hooked, &id, &failure, &attempts, streaming).await?;
    let (selected, kept) = selected_attempt(outcome, &attempts).await?;
    let log = RequestLog {
        state: Arc::clone(&hooked.logging),
        exit,
        failure: failure.exit,
        bridged: kept.bridged,
        cache: kept.cache.write,
    };
    let called = CalledRequest {
        log,
        hooked,
        headers: HeaderMap::new(),
        cache_key: kept.cache.key,
    };
    served(selected, kept.shape, called, attempts)
}

// A fallback can replace the stream before its first visible event. Use that attempt's provider, headers and cache write.
async fn selected_attempt(
    outcome: MessagesOutcome,
    attempts: &Arc<Attempts>,
) -> Result<(MessagesOutcome, Kept), Box<Response>> {
    let take = || {
        attempts
            .kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    };
    let first = take().ok_or_else(|| Box::new(internal("missing Responses attempt")))?;
    let MessagesOutcome::Stream {
        mut source,
        mut hidden,
    } = outcome
    else {
        return Ok((outcome, first));
    };
    let context = Context::current_with_value(Arc::clone(attempts));
    let mut items = source.items.peekable();
    let _first = Pin::new(&mut items).peek().with_context(context).await;
    source.items = items.boxed();
    let kept = if let Some(adopted) = take() {
        hidden = transcode(&adopted.stream_headers)
            .map_err(|error| Box::new(internal(&error.to_string())))?;
        adopted
    } else {
        first
    };
    Ok((MessagesOutcome::Stream { source, hidden }, kept))
}

fn attempts_for(state: &CreateState, failure: &CreateExit) -> Result<Arc<Attempts>, Box<Response>> {
    let server = &state.server;
    let sdk = SdkHooks::snapshot(&server.sdk_callbacks, &server.shared.proxy_logging)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    let attempts = Arc::new(Attempts {
        sdk: Arc::new(sdk),
        chat: state.chat.clone(),
        cache: Arc::clone(&state.cache),
        failure: Arc::clone(&failure.exit),
        kept: Mutex::default(),
        outputs: Mutex::default(),
    });
    Ok(attempts)
}

async fn invoke(
    hooked: &mut Hooked,
    id: &str,
    failure: &CreateExit,
    attempts: &Arc<Attempts>,
    streaming: bool,
) -> Result<MessagesOutcome, Box<Response>> {
    let (route, scope) = steps(&failure.server, hooked)?;
    let admin = auth_is_proxy_admin(&hooked.hooks.key);
    let context = Context::current_with_value(Arc::clone(attempts));
    let data = hooked.data.clone();
    let logging = &hooked.logging;
    let stamped = async {
        let called = route.call(data.clone(), admin, Some(logging)).await;
        let outcome = match called {
            Err(MessagesCallError::UserConfig) => {
                user_responses(&failure.server, scope, &data).await?
            }
            result => result?,
        };
        Ok((outcome, Utc::now().fixed_offset()))
    }
    .with_context(context);
    match hooked.hooks.during(&mut hooked.data, id, stamped).await {
        Ok((answer, when)) => {
            hooked.answered_at = when;
            Ok(answer)
        }
        Err(CallFailure::Hook(error)) => Err(Box::new(hook_answer(error, streaming))),
        Err(CallFailure::Call(error)) => {
            let failed = FailedCreate {
                logging: Some(&hooked.logging),
                key: &hooked.hooks.key,
                data: &hooked.data,
                call_id: id,
            };
            Err(Box::new(Box::pin(failure.call_failed(error, failed)).await))
        }
    }
}

fn served(
    outcome: MessagesOutcome,
    shape: Shape,
    called: CalledRequest,
    attempts: Arc<Attempts>,
) -> Served {
    match (shape, outcome) {
        (Shape::Raw(raw), MessagesOutcome::Message { hidden, .. }) => {
            Ok((ResponsesResult::Raw(raw), called, hidden))
        }
        (Shape::Typed, MessagesOutcome::Message { body, hidden }) => {
            let stamped = StampedResponse {
                response: transcode(&body)
                    .map_err(|error| Box::new(internal(&error.to_string())))?,
                hidden: transcode(&hidden)
                    .map_err(|error| Box::new(internal(&error.to_string())))?,
            };
            Ok((
                ResponsesResult::Responses(Box::new(stamped)),
                called,
                hidden,
            ))
        }
        (Shape::Stream(setup), MessagesOutcome::Stream { source, hidden }) => {
            let live = CreateLive {
                setup: *setup,
                source: Box::new(RoutedSource {
                    items: source.items,
                    attempts,
                }),
            };
            Ok((ResponsesResult::Live(Box::new(live)), called, hidden))
        }
        (Shape::Raw(_) | Shape::Typed, MessagesOutcome::Stream { .. })
        | (Shape::Stream(_), MessagesOutcome::Message { .. }) => {
            Err(Box::new(internal("unexpected Responses answer shape")))
        }
    }
}

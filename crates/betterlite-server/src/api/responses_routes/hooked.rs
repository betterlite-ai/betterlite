use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_create_http::service::{CreateLive, StreamSetup};
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_logging::logging_failure::FailureClock as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};
use betterlite_sdk::router_completion::types::AttemptScope;
use opentelemetry::{Context, context::FutureExt as _};
use tokio::sync::Mutex as AsyncMutex;

use super::answer::{CalledRequest, RequestLog};
use super::attempt::{Attempts, Shape, events::routed_source};
use super::blocked::hook_answer;
use super::failed::{CreateExit, FailedCreate};
use super::handler::{CreateState, Planned};
use crate::api::responses_read_routes::error::internal;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::router_routing::{responses_routing, routed, user_responses};
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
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
        routed(outcome, false).await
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
    let executor = calls
        .call_types
        .executors
        .executor(CALL_TYPE)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    let read_through = server.model_read_through.read_through.clone();
    let direct = ["api_key", "api_base", "router_settings_override"]
        .iter()
        .any(|key| hooked.data.contains_key(*key));
    let routing = (shared.router_views.current().is_some() || read_through.is_some() && !direct)
        .then(|| responses_routing(Arc::clone(&shared.router), &calls));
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
    let attempts = Arc::new(Attempts {
        chat: state.chat.clone(),
        cache: Arc::clone(&state.cache),
        logging: Arc::clone(&hooked.logging),
        failure: Arc::clone(&failure.exit),
        state: AsyncMutex::default(),
        logged: Arc::default(),
        call_id: id.clone(),
    });
    let streaming = hooked.data.get("stream").and_then(JsonValue::as_bool) == Some(true);
    exit.defer_for_guardrails(&hooked.logging, streaming).await;
    let outcome = invoke(&mut hooked, &id, &failure, &attempts, streaming).await?;
    let Some(kept) = attempts.state.lock().await.kept.take() else {
        return Err(Box::new(internal("missing Responses attempt")));
    };
    let log = RequestLog {
        state: Arc::clone(&hooked.logging),
        exit,
        failure: failure.exit,
        logged: Arc::clone(&attempts.logged),
        bridged: kept.bridged,
        cache: kept.cache.write,
    };
    let called = CalledRequest {
        log,
        hooked,
        headers: HeaderMap::new(),
        cache_key: kept.cache.key,
    };
    served(outcome, kept.shape, called, attempts)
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
    let context = Context::current_with_value(Arc::clone(attempts)).with_value(scope);
    let data = hooked.data.clone();
    let logging = &hooked.logging;
    let stamped = async {
        let called = route.call(data.clone(), admin, Some(logging)).await;
        let outcome = match called {
            Err(MessagesCallError::UserConfig) => user_responses(&failure.server, &data).await?,
            result => result?,
        };
        Ok((outcome, failure.exit.runtime.clock.now()))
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
        (Shape::Body(body), MessagesOutcome::Message { hidden, .. }) => Ok((body, called, hidden)),
        (selected, MessagesOutcome::Stream { source, hidden }) => {
            let setup = if let Shape::Stream(live) = selected {
                Arc::unwrap_or_clone(live)
            } else {
                let name = hidden
                    .get("litellm_model_name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                let (provider, model) = name.split_once('/').unwrap_or(("openai", name));
                StreamSetup {
                    model: model.to_owned(),
                    custom_llm_provider: provider.to_owned(),
                    litellm_metadata: None,
                    request_data: None,
                    call_type: Some(CALL_TYPE.to_owned()),
                }
            };
            let live = CreateLive {
                setup,
                source: routed_source(source.items, attempts),
            };
            Ok((ResponsesResult::Live(Box::new(live)), called, hidden))
        }
        (Shape::Stream(_), MessagesOutcome::Message { .. }) => {
            Err(Box::new(internal("unexpected Responses answer shape")))
        }
    }
}

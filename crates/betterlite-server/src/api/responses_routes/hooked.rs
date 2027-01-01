use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create_http::service::CreateLive;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_logging::logging_failure::FailureClock as _;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::pre_call_deployment_hook;
use betterlite_sdk::call_wrapper::{error::plain_error, state::LoggingHandle};
use betterlite_sdk::router_call_contract::{GenericRequest, error::GenericError};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::AttemptScope;
use opentelemetry::{Context, context::FutureExt as _};
use tokio::sync::Mutex as AsyncMutex;

use super::answer::{CalledRequest, RequestLog};
use super::attempt::{Attempts, Shape, events::routed_source};
use super::blocked::hook_answer;
use super::failed::{CreateExit, FailedCreate};
use super::handler::{CreateState, Planned, placed, projected};
use super::provider::Provider;
use crate::api::responses_read_routes::error::internal;
use crate::app::inference::gateway_compaction::GatewayCompaction;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::router_routing::responses::{opened, user_responses};
use crate::app::inference::router_routing::{calls_routing, routed};
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{MessagesCallError, MessagesCallParts, MessagesCallSteps};
use crate::pre_call::step_port::PreCallOutput;
use crate::routes::chat::call_hooks::{CallFailure, Hooked};
use crate::state::ServerState;

type Served = Result<(ResponsesResult, CalledRequest, Object), Box<Response>>;

pub(super) async fn call(
    planned: Planned,
    prepared: PreCallOutput,
    state: &CreateState,
    compaction: GatewayCompaction,
) -> Served {
    let (call_id, mut hooked) = planned.hooks.attach(prepared);
    let attempts = Arc::new(Attempts {
        caller: planned.caller,
        chat: state.chat.clone(),
        cache: Arc::clone(&state.cache),
        logging: LoggingHandle {
            state: Arc::clone(&hooked.logging),
            correlation: Arc::default(),
            deferred: Arc::default(),
        },
        failure: Arc::clone(&planned.failure.exit),
        state: AsyncMutex::default(),
        call_id,
    });
    let streaming = hooked.data.get("stream").and_then(JsonValue::as_bool) == Some(true);
    let exit = planned.exit;
    exit.defer_for_guardrails(&hooked.logging, streaming).await;
    let failure = planned.failure;
    let outcome = invoke(&mut hooked, &failure, &attempts, streaming, compaction).await?;
    let Some(kept) = attempts.state.lock().await.kept.take() else {
        return Err(Box::new(internal("missing Responses attempt")));
    };
    let stream_cache = kept.cache;
    let log = RequestLog {
        state: Arc::clone(&hooked.logging),
        exit,
        failure: failure.exit,
        attempts,
        bridged: kept.bridged,
        cache: stream_cache.write,
    };
    let called = CalledRequest {
        log,
        hooked,
        headers: HeaderMap::new(),
        cache_key: stream_cache.key,
    };
    served(outcome, kept.shape, called)
}

async fn invoke(
    ended: &mut Hooked,
    failure: &CreateExit,
    attempts: &Arc<Attempts>,
    streaming: bool,
    compaction: GatewayCompaction,
) -> Result<MessagesOutcome, Box<Response>> {
    let id = &attempts.call_id;
    let (route, scope) = steps(&failure.server, ended, attempts)?;
    let admin = auth_is_proxy_admin(&ended.hooks.key);
    let context = Context::current_with_value(Arc::clone(attempts))
        .with_value(scope)
        .with_value(compaction);
    let data = ended.data.clone();
    let logging = &ended.logging;
    let stamped = async {
        let called = route.call(data.clone(), admin, Some(logging)).await;
        let outcome = match called {
            Err(MessagesCallError::UserConfig) => user_responses(&failure.server, &data).await?,
            result => result?,
        };
        Ok((opened(outcome).await?, failure.exit.runtime.clock.now()))
    }
    .with_context(context);
    match ended.hooks.during(&mut ended.data, id, stamped).await {
        Ok((answer, when)) => {
            ended.answered_at = when;
            Ok(answer)
        }
        Err(CallFailure::Hook(error)) => Err(Box::new(hook_answer(error, streaming))),
        Err(CallFailure::Call(error)) => {
            let failed = FailedCreate {
                logging: Some(&ended.logging),
                key: &ended.hooks.key,
                data: &ended.data,
                call_id: id,
            };
            Err(Box::new(Box::pin(failure.call_failed(error, failed)).await))
        }
    }
}

pub(super) async fn deployment_hooked(
    provider: &Provider,
    args: &RequestMap,
) -> Result<(ResponsesCreateCall, RequestMap, Object), GenericError> {
    let unreadable = |error: ResponseRewriteError| plain_error(&error.to_string());
    let mut request = args.clone();
    let deployment = &provider.deployment;
    request.insert(
        "model".to_owned(),
        Json::Text(deployment.litellm_model.clone()),
    );
    request.insert(
        "api_base".to_owned(),
        Json::Text(deployment.api_base.clone()),
    );
    let hooked = pre_call_deployment_hook(&provider.sdk.deployment, &request, CALL_TYPE)
        .await
        .map_err(|error| plain_error(&error.to_string()))?;
    let fields = transcode(&hooked).map_err(unreadable)?;
    let call = projected(&fields)?;
    let hooked_data = transcode(&hooked).map_err(unreadable)?;
    Ok((placed(call, deployment), hooked, hooked_data))
}

fn served(outcome: MessagesOutcome, shape: Shape, called: CalledRequest) -> Served {
    match (shape, outcome) {
        (Shape::Body(body), MessagesOutcome::Message { hidden, .. }) => Ok((body, called, hidden)),
        (Shape::Stream(setup), MessagesOutcome::Stream { source, hidden }) => {
            let live = CreateLive {
                setup: Arc::unwrap_or_clone(setup),
                source: routed_source(source.items, Arc::clone(&called.log.attempts)),
            };
            Ok((ResponsesResult::Live(Box::new(live)), called, hidden))
        }
        (Shape::Stream(_), MessagesOutcome::Message { .. })
        | (Shape::Body(_), MessagesOutcome::Stream { .. }) => {
            Err(Box::new(internal("unexpected Responses answer shape")))
        }
    }
}

struct Direct(Arc<RouterCallTypes>, AttemptScope);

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
            logging: self.1.logging.clone(),
            caller: self.1.caller.clone(),
        };
        let direct = self
            .0
            .executors
            .executor(CALL_TYPE)
            .map_err(generic_failure)?;
        let outcome = direct.call(request).await.map_err(generic_failure)?;
        routed(outcome)
    }
}

fn steps(
    server: &Arc<ServerState>,
    hooked: &Hooked,
    attempts: &Attempts,
) -> Result<(MessagesCallSteps, AttemptScope), Box<Response>> {
    let calls = router_calls(server).map_err(|error| Box::new(internal(&error.to_string())))?;
    let scope = AttemptScope {
        caller: attempts
            .caller
            .as_ref()
            .map(|caller| Arc::clone(&caller.auth)),
        logging: Some(attempts.logging.clone()),
    };
    let shared = &server.shared;
    let read_through = server.model_read_through.read_through.clone();
    let direct = ["api_key", "api_base", "router_settings_override"]
        .iter()
        .any(|key| hooked.data.contains_key(*key));
    let routing = (shared.router_views.current().is_some() || read_through.is_some() && !direct)
        .then(|| calls_routing(CALL_TYPE, Arc::clone(&shared.router), &calls));
    let parts = MessagesCallParts {
        dispatch: Arc::new(Direct(calls.call_types, scope.clone())),
        routing,
        read_through,
        mock: server.config.sections.mock_testing_params,
        user_model: None,
    };
    Ok((MessagesCallSteps::new(CALL_TYPE, parts), scope))
}

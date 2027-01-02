pub(crate) mod error;
pub(crate) mod failure;
pub(crate) mod tests;

use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};
use std::{collections::BTreeMap, future::Future, pin::pin};

use axum::http::{HeaderMap, HeaderName, HeaderValue, header::Entry};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::{detailed_timing::DetailedTiming, settings::JsonValue};
use betterlite_context::call_context::{CallContext as DispatchContext, CallInputs};
use betterlite_core::dispatch::{Dispatch, error::DispatchError};
use betterlite_core::operation::{CallResult, Operation};
use betterlite_core::routes::{CallType, hook_call_type::HookCallType};
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset, Utc};
use futures_util::future::{Either, FutureExt as _, select};
use opentelemetry::Context;
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::api::{request_intake::IntakeCaller, vector_management_read::caller::CallerView};
use crate::app::inference::chat_stream::guardrail_headers;
use crate::app::inference::success_logging::SuccessExit;
use crate::custom_headers::{custom_headers, input::CustomHeadersInput};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::step_port::{PreCall, PreCallOutput};
use crate::proxy_logging::state::ProxyLogging;
// ast-grep-ignore: no-long-names - the name LiteLLM's route calls it by
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as headers_hook;
use crate::proxy_logging::state::route_hooks::{
    during_call_hook, post_call_success_hook, update_request_status,
};
use crate::state::ServerState;

use self::error::HookSetupError;

// what ended a hooked call: the during-call hook, or the call itself
pub(crate) enum CallFailure<E> {
    Hook(ProxyHookError),
    Call(E),
}

// pre_call_step builds a router, so a route without the server at build time builds it once, on its first request
pub(crate) type StepSlot = Arc<OnceCell<Arc<dyn PreCall<UserAPIKeyAuth>>>>;

// a hooked route's call: its id, its clock, whether its error bodies carry the id, and the step's hooks and data when the step ran
pub(crate) struct RouteCall<'id> {
    pub(crate) id: &'id str,
    pub(crate) started: Instant,
    pub(crate) include_call_id: bool,
    pub(crate) stepped: Option<Hooked>,
    // the handlers a stepped call logs its served reply on; a bare route logs none
    pub(crate) exit: Option<SuccessExit>,
}

pub(crate) struct Hooked {
    pub(crate) hooks: RouteHooks,
    pub(crate) data: JsonMap,
    pub(crate) logging: Arc<Mutex<LoggingState>>,
    // the instant the model call resolved, stamped before a pending during-call hook is awaited
    pub(crate) answered_at: DateTime<FixedOffset>,
}

pub(crate) async fn dispatch_call(
    dispatch: &Dispatch,
    operation: Operation,
    call_id: &str,
    hooked: Option<&mut Hooked>,
) -> Result<CallResult, CallFailure<DispatchError>> {
    let context = DispatchContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::new_v4,
        deadline: None,
        privacy: inherited_privacy(),
    });
    if let (Operation::Chat(_), Some(step)) = (&operation, &hooked) {
        step.prepare_chat_log();
    }
    let call = dispatch.execute(operation, &context);
    match hooked {
        Some(step) => {
            let stamped = async {
                let answer = call.await;
                step.answered_at = Utc::now().fixed_offset();
                answer
            };
            step.hooks.during(&mut step.data, call_id, stamped).await
        }
        None => call.await.map_err(CallFailure::Call),
    }
}

// _inherited_message_logging_disabled: a caller such as Lens puts its privacy in the context around the in-process call
pub(crate) fn inherited_privacy() -> bool {
    Context::map_current(|context| {
        context
            .get::<PrivacyContext>()
            .is_some_and(|inherited| inherited.message_logging_disabled)
    })
}

pub(crate) fn apply_privacy(state: &mut LoggingState) {
    if inherited_privacy() {
        let params = &mut state.callback_dynamic_params;
        params.insert("turn_off_message_logging".to_owned(), Json::Bool(true));
    }
}

// the ProxyLogging calls _process_llm_request makes around one route's model call
pub(crate) struct RouteHooks {
    pub(crate) logging: Arc<ProxyLogging>,
    pub(crate) key: UserAPIKeyAuth,
    pub(crate) call_type: CallType,
    pub(crate) tasks: TaskTracker,
    // dict(request.headers), as the headers hook receives it
    pub(crate) request_headers: BTreeMap<String, String>,
}

impl RouteHooks {
    // user_api_key_auth hands every route a key; without an auth stage LiteLLM's is an empty UserAPIKeyAuth
    pub(crate) fn new(
        server: &ServerState,
        caller: &IntakeCaller,
        call_type: CallType,
    ) -> Result<Self, HookSetupError> {
        let key = match caller.auth.as_ref() {
            Some(auth) => {
                CallerView::from_principal(&auth.principal)
                    .map_err(|source| HookSetupError::Principal {
                        source: Box::new(source),
                    })?
                    .key
            }
            None => {
                default_management_auth(None).map_err(|source| HookSetupError::Key { source })?
            }
        };
        Ok(Self::for_key(server, key, &caller.headers, call_type))
    }

    // a route that resolved its caller's key already hands it in beside the request's headers
    pub(crate) fn for_key(
        server: &ServerState,
        key: UserAPIKeyAuth,
        headers: &HeaderMap,
        call_type: CallType,
    ) -> Self {
        Self {
            logging: Arc::clone(&server.shared.proxy_logging),
            key,
            call_type,
            tasks: server.shared.http.tracker.clone(),
            request_headers: header_texts(headers),
        }
    }

    pub(crate) fn attach(self, mut output: PreCallOutput) -> (String, Hooked) {
        apply_privacy(&mut output.logging);
        let logged = &output.logging.litellm_call_id;
        let field = output.data.get("litellm_call_id");
        let call_id = field.and_then(JsonValue::as_str);
        let id = call_id.unwrap_or(logged).to_owned();
        let step = Hooked {
            hooks: self,
            data: output.data,
            logging: Arc::new(Mutex::new(output.logging)),
            answered_at: Utc::now().fixed_offset(),
        };
        (id, step)
    }

    // LiteLLM starts the hook task before the call task and gathers both; the call still reaches the provider when the hook refuses
    pub(crate) async fn during<T, E, F>(
        &self,
        data: &mut JsonMap,
        call_id: &str,
        call: F,
    ) -> Result<T, CallFailure<E>>
    where
        F: Future<Output = Result<T, E>>,
    {
        let call_type = HookCallType::Known(self.call_type);
        let answer = Self::during_call(&self.logging, &self.key, call_type, data, call).await?;
        self.succeeded(call_id);
        Ok(answer)
    }

    pub(crate) async fn during_call<T, E, F>(
        logging: &ProxyLogging,
        key: &UserAPIKeyAuth,
        call_type: HookCallType,
        data: &mut JsonMap,
        call: F,
    ) -> Result<T, CallFailure<E>>
    where
        F: Future<Output = Result<T, E>>,
    {
        let hook = pin!(during_call_hook(logging, data, key, call_type));
        let dispatched = pin!(call);
        let answer = match select(hook, dispatched).await {
            Either::Left((Ok(()), pending)) => pending.await.map_err(CallFailure::Call)?,
            Either::Left((Err(error), pending)) => {
                // An immediate refusal still gives dispatch its first poll, but never waits on the provider.
                drop(pending.now_or_never());
                return Err(CallFailure::Hook(error));
            }
            Either::Right((Ok(answer), pending)) => {
                pending.await.map_err(CallFailure::Hook)?;
                answer
            }
            Either::Right((Err(error), _hook)) => return Err(CallFailure::Call(error)),
        };
        Ok(answer)
    }

    // asyncio.create_task(update_request_status(...)): the write runs on the server's tracker and the answer never waits on it
    fn succeeded(&self, call_id: &str) {
        let logging = Arc::clone(&self.logging);
        let id = call_id.to_owned();
        drop(self.tasks.spawn(async move {
            update_request_status(&logging, &id, RequestStatus::Success).await;
        }));
    }

    // a stream's headers: the guardrail headers from the hooked data, then the headers hook's answer over them before the body starts
    pub(crate) async fn stream_headers(&self, data: &JsonMap, headers: &mut HeaderMap) {
        guardrail_headers(headers, data);
        let response = JsonValue::Null;
        let request_headers = Some(&self.request_headers);
        let added = headers_hook(&self.logging, data, &self.key, &response, request_headers);
        overlay(headers, added.await);
    }

    // post_call_success_hook's answer is the body the client gets; the headers hook reads it and its headers win
    pub(crate) async fn answer(
        &self,
        data: &mut JsonMap,
        mut body: JsonValue,
        headers: &mut HeaderMap,
    ) -> Result<JsonValue, ProxyHookError> {
        const HIDDEN: &str = "_hidden_params";
        // Only the route can supply the deployment id. Discard any provider-supplied hidden headers.
        if let JsonValue::Object(fields) = &mut body {
            let model = headers.get("x-litellm-model-id");
            let id = model.and_then(|value| value.to_str().ok());
            fields.insert(HIDDEN.to_owned(), JsonValue::from_iter([("model_id", id)]));
        }
        let mut answered = post_call_success_hook(&self.logging, data, &self.key, body).await?;
        let hidden = answered.as_object_mut().and_then(|map| map.remove(HIDDEN));
        let raw = hidden.and_then(|mut obj| obj.as_object_mut()?.remove("additional_headers"));
        if let Some(JsonValue::Object(extra)) = raw {
            overlay_hook_headers(headers, extra);
        }
        guardrail_headers(headers, &*data);
        let request_headers = Some(&self.request_headers);
        let added = headers_hook(&self.logging, data, &self.key, &answered, request_headers);
        overlay(headers, added.await);
        Ok(answered)
    }
}

fn overlay_hook_headers(headers: &mut HeaderMap, extra: JsonMap) {
    let mut input = CustomHeadersInput::default();
    for (name, value) in extra {
        input.extra.push((name.to_ascii_lowercase(), value));
    }
    let mut rendered = custom_headers(&input, DetailedTiming::default());
    // Only overlay hook fields, leaving the route's own headers intact.
    for (name, _) in input.extra {
        if let Ok(Entry::Occupied(entry)) = rendered.try_entry(name.as_str()) {
            let (field, value) = entry.remove_entry();
            headers.insert(field, value);
        }
    }
}

// _read_request_body: an empty body is {}; a body that is no JSON object skips the step, so the route's own parse refuses it
pub(crate) fn request_data(body: &[u8]) -> Option<JsonMap> {
    if body.is_empty() {
        return Some(JsonMap::new());
    }
    serde_json::from_slice(body).ok()
}

// dict(request.headers): a value that is no visible ASCII text is left out
pub(crate) fn header_texts(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut texts = BTreeMap::new();
    for (name, value) in headers {
        if let Ok(text) = value.to_str() {
            texts.insert(name.as_str().to_owned(), text.to_owned());
        }
    }
    texts
}

pub(crate) fn overlay(headers: &mut HeaderMap, added: BTreeMap<String, String>) {
    for (name, text) in added {
        match (name.parse::<HeaderName>(), HeaderValue::try_from(text)) {
            (Ok(header), Ok(value)) => {
                headers.insert(header, value);
            }
            (Err(error), _) => tracing::warn!(header = %name, %error, "invalid header name"),
            (Ok(_), Err(error)) => tracing::warn!(header = %name, %error, "invalid header value"),
        }
    }
}

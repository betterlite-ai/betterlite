pub(crate) mod failure;
pub(crate) mod tests;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::time::Instant;

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::FutureExt as _;
use futures_util::future::{Either, select};
use tokio::sync::OnceCell;
use tokio_util::task::TaskTracker;

use crate::api::request_intake::IntakeCaller;
use crate::api::vector_management_read::caller::CallerView;
use crate::api::vector_management_read::error::ManagementReadError;
use crate::app::inference::chat_stream::guardrail_headers;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call_step::PreCall;
use crate::proxy_logging::state::ProxyLogging;
// ast-grep-ignore: no-long-names - the name LiteLLM's route calls it by
use crate::proxy_logging::state::route_hooks::post_call_response_headers_hook as headers_hook;
use crate::proxy_logging::state::route_hooks::{
    during_call_hook, post_call_success_hook, update_request_status,
};
use crate::state::ServerState;

#[derive(Debug, thiserror::Error)]
pub(crate) enum HookSetupError {
    #[error("the caller's key could not be read: {source}")]
    Principal {
        #[source]
        source: Box<ManagementReadError>,
    },
    #[error("the default key could not be built: {source}")]
    Key {
        #[source]
        source: AuthError,
    },
}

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
}

pub(crate) struct Hooked {
    pub(crate) hooks: RouteHooks,
    pub(crate) data: JsonMap,
}

impl RouteCall<'_> {
    // a bare call runs as it is; a stepped one runs joined with the during-call hook
    pub(crate) async fn run<T, E, F>(&mut self, call: F) -> Result<T, CallFailure<E>>
    where
        F: Future<Output = Result<T, E>>,
    {
        match self.stepped.as_mut() {
            Some(step) => step.hooks.during(&mut step.data, self.id, call).await,
            None => call.await.map_err(CallFailure::Call),
        }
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
        let mut request_headers = BTreeMap::new();
        for (name, value) in &caller.headers {
            if let Ok(text) = value.to_str() {
                request_headers.insert(name.as_str().to_owned(), text.to_owned());
            }
        }
        Ok(Self {
            logging: Arc::clone(&server.shared.proxy_logging),
            key,
            call_type,
            tasks: server.shared.http.tracker.clone(),
            request_headers,
        })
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
        let hook = pin!(during_call_hook(&self.logging, data, &self.key, call_type));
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
        self.succeeded(call_id);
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
        body: JsonValue,
        headers: &mut HeaderMap,
    ) -> Result<JsonValue, ProxyHookError> {
        let answered = post_call_success_hook(&self.logging, data, &self.key, body).await?;
        guardrail_headers(headers, &*data);
        let request_headers = Some(&self.request_headers);
        let added = headers_hook(&self.logging, data, &self.key, &answered, request_headers);
        overlay(headers, added.await);
        Ok(answered)
    }
}

// _read_request_body: an empty body is {}; a body that is no JSON object skips the step, so the route's own parse refuses it
pub(crate) fn request_data(body: &[u8]) -> Option<JsonMap> {
    if body.is_empty() {
        return Some(JsonMap::new());
    }
    serde_json::from_slice(body).ok()
}

// the client's own keys with the step's values, so hook edits reach the provider; the model stays the one the client named
pub(crate) fn provider_body(client: &JsonMap, data: &JsonMap) -> JsonMap {
    let mut sent = JsonMap::new();
    for (name, value) in client {
        let chosen = if name == "model" {
            Some(value)
        } else {
            data.get(name)
        };
        if let Some(kept) = chosen {
            sent.insert(name.clone(), kept.clone());
        }
    }
    // the step adds stream_options when always_include_stream_usage turns usage on
    if let Some(options) = data.get("stream_options") {
        sent.insert(String::from("stream_options"), options.clone());
    }
    sent
}

pub(crate) fn overlay(headers: &mut HeaderMap, added: BTreeMap<String, String>) {
    for (name, text) in added {
        match (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(text),
        ) {
            (Ok(header), Ok(value)) => {
                headers.insert(header, value);
            }
            (Err(error), _) => {
                tracing::warn!(header = %name, %error, "an added header name is not valid");
            }
            (Ok(_), Err(error)) => {
                tracing::warn!(header = %name, %error, "an added header value is not valid");
            }
        }
    }
}

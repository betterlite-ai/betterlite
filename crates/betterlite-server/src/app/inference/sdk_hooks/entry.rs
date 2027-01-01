use super::continuation::Direct;
use super::{
    Arc, Json, PreRequestHook, RequestMap, SdkHooks, SearchShortCircuit, converted, messages,
};
use super::{Context, Mutex};
use crate::app::inference::router_completion::proxy_seam;
use crate::app::inference::router_routing::failure::class_failure;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::routes::anthropic_messages::dispatch_and_routing;
use crate::routes::anthropic_messages::gateway::{GatewayMessagesDispatch, GatewayRouterMessages};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{
    CallSettings, MessagesNativeCallResult as ResultKind, MessagesNativeRequest,
};
use betterlite_core::api::messages_native_execute::error::RaisedException;
use betterlite_core::api::messages_native_execute::{
    entry::MessagesEntryResult as Answer,
    error::MessagesExecuteError as Error,
    seams::{InterceptorRequest, MessagesInterceptor, SearchRequest, advisor_requested},
};
use betterlite_error::error::ErrorClass;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::MessagesFailure;
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_generic::ports::MessagesLog;
use chrono::Utc;
use opentelemetry::context::FutureExt as _;
use serde_json::Number;
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};

// The gateway renders exceptions at the HTTP boundary. Retain the SDK exception for router fallbacks.
struct Capture<Hook: ?Sized> {
    hook: Arc<Hook>,
    entry: Arc<Entry>,
}
#[async_trait]
impl PreRequestHook for Capture<dyn PreRequestHook> {
    fn callback_name(&self) -> &str {
        self.hook.callback_name()
    }
    async fn pre_request(
        &self,
        model: &str,
        messages: &[Json],
        kwargs: &mut RequestMap,
    ) -> Result<Option<RequestMap>, Error> {
        let result = self.hook.pre_request(model, messages, kwargs).await;
        let fields = result.inspect_err(|error| self.entry.record(error))?;
        let modified = fields.as_ref().unwrap_or(kwargs);
        let initial = Json::Bool(self.entry.original_stream);
        let stream = modified.get("stream").unwrap_or(&initial) == &Json::Bool(true);
        self.entry.stream.store(stream, Ordering::Relaxed);
        Ok(fields)
    }
}
#[async_trait]
impl SearchShortCircuit for Capture<dyn SearchShortCircuit> {
    fn callback_name(&self) -> &str {
        self.hook.callback_name()
    }
    async fn try_short_circuit_search(
        &self,
        request: &SearchRequest<'_>,
    ) -> Result<Option<Json>, Error> {
        let result = self.hook.try_short_circuit_search(request).await;
        result.inspect_err(|error| self.entry.record(error))
    }
}
pub(super) enum EntryResult {
    Returned(MessagesOutcome),
    Sent(MessagesOutcome),
}
pub(super) struct Entry {
    original_stream: bool,
    stream: AtomicBool,
    sent: OnceLock<(RequestMap, bool)>,
    class: OnceLock<ErrorClass>,
    native: Option<Arc<dyn MessagesDispatcher>>,
}
impl Entry {
    pub(super) fn new(args: &RequestMap, native: Option<Arc<dyn MessagesDispatcher>>) -> Arc<Self> {
        let original_stream = matches!(args.get("stream"), Some(Json::Bool(true)));
        Arc::new(Self {
            original_stream,
            native,
            stream: AtomicBool::new(original_stream),
            sent: OnceLock::new(),
            class: OnceLock::new(),
        })
    }
    fn record(&self, error: &Error) {
        if let Error::Classified(class) = error {
            self.class.get_or_init(|| class.as_ref().clone());
        }
    }
    pub(super) fn failure(&self, error: &MessagesCallError) -> GenericError {
        if let Some(class) = self.class.get() {
            return GenericError::from(FailureCause::Messages {
                class: class.clone(),
                error: Arc::new(Error::Classified(Box::new(class.clone()))),
            });
        }
        let message = error.to_string();
        let fallback = messages::status_class(error.status(), &message);
        GenericError::from(fallback.unwrap_or_else(|| plain_error(&message)))
    }
    // Only the next gateway entry inherits this snapshot. Advisor subcalls read their own.
    fn callbacks(self: &Arc<Self>, hooks: &SdkHooks) -> Context {
        let mut inner = SdkHooks::default();
        for callback in &hooks.pre_request {
            let hook = Arc::clone(callback);
            let entry = Arc::clone(self);
            inner.pre_request.push(Arc::new(Capture { hook, entry }));
        }
        for callback in &hooks.search {
            let hook = Arc::clone(callback);
            let entry = Arc::clone(self);
            inner.search.push(Arc::new(Capture { hook, entry }));
        }
        Context::current_with_value(Mutex::new(Some(inner)))
    }
    pub(super) async fn run(
        self: &Arc<Self>,
        hooks: &SdkHooks,
        state: &Arc<ServerState>,
        args: &mut RequestMap,
    ) -> Result<EntryResult, MessagesCallError> {
        let data = converted(&*args).map_err(|class| class_failure(&class))?;
        let project: Arc<dyn MessagesInterceptor> = Arc::<Self>::clone(self);
        let clock = Arc::new(|| Utc::now().fixed_offset());
        let gateway = GatewayMessagesDispatch::new(state, Arc::from([project]), clock);
        let call = gateway.dispatch(data, None);
        let answer = call.with_context(self.callbacks(hooks)).await?;
        let Some((fields, advisor)) = self.sent.get() else {
            return Ok(EntryResult::Returned(answer));
        };
        args.retain(|name, _| name == "api_key");
        args.extend(fields.clone());
        if *advisor {
            let (registered, _routing) = dispatch_and_routing(state);
            let input = converted(&*args).map_err(|class| class_failure(&class))?;
            let call_advisor = registered.dispatch(input, None);
            let context = self.callbacks(&SdkHooks::default());
            let result = call_advisor.with_context(context).await?;
            return Ok(EntryResult::Returned(result));
        }
        Ok(EntryResult::Sent(answer))
    }
}

#[async_trait]
impl MessagesInterceptor for Entry {
    fn can_handle(&self, _tools: Option<&[Json]>, _provider: Option<&str>) -> bool {
        true
    }
    async fn handle(&self, request: &InterceptorRequest<'_>) -> Result<Answer, Error> {
        let advisor = advisor_requested(request.tools, request.custom_llm_provider);
        let stream = self.stream.load(Ordering::Relaxed);
        let named = arguments(request, if advisor { request.stream } else { stream });
        let mut fields = request.kwargs.clone();
        fields.extend(named.clone());
        self.sent.get_or_init(|| (fields, advisor));
        if !advisor && let Some(dispatch) = &self.native {
            return send(dispatch.as_ref(), request, named).await;
        }
        Ok(Answer::Response(Json::Object(RequestMap::new())))
    }
}
// B1118 has resolved the provider, injected cache marks and merged named arguments here.
// InterceptorRequest.stream is the client's original intent, so take the hook's flag separately.
fn arguments(request: &InterceptorRequest<'_>, stream: bool) -> RequestMap {
    let mut fields = RequestMap::new();
    let tokens = Json::Number(Number::from(request.max_tokens));
    fields.insert("model".to_owned(), Json::Text(request.model.to_owned()));
    fields.insert("messages".to_owned(), Json::List(request.messages.to_vec()));
    fields.insert("max_tokens".to_owned(), tokens);
    fields.insert("stream".to_owned(), Json::Bool(stream));
    let text = |value: &str| Json::Text(value.to_owned());
    let provider = request.custom_llm_provider.map(text);
    let tools = request.tools.map(|items| Json::List(items.to_vec()));
    for (name, value) in [
        ("metadata", request.metadata.cloned()),
        ("stop_sequences", request.stop_sequences.cloned()),
        ("system", request.system.cloned()),
        ("temperature", request.temperature.cloned()),
        ("thinking", request.thinking.cloned()),
        ("tool_choice", request.tool_choice.cloned()),
        ("tools", tools),
        ("top_k", request.top_k.cloned()),
        ("top_p", request.top_p.cloned()),
        ("api_base", request.api_base.map(text)),
        ("custom_llm_provider", provider),
    ] {
        if let Some(field) = value {
            fields.insert(name.to_owned(), field);
        }
    }
    fields
}
pub(super) fn dispatcher(
    state: &Arc<ServerState>,
    port: &Direct<'_>,
) -> Result<Option<Arc<dyn MessagesDispatcher>>, MessagesCallError> {
    let Direct::Native(_, logging) = port else {
        return Ok(None);
    };
    let seam =
        proxy_seam(state).map_err(|error| class_failure(&plain_error(&error.to_string())))?;
    let gateway = GatewayRouterMessages::new(state, &seam)
        .map_err(|error| class_failure(&plain_error(&error.to_string())))?;
    let Some(log) = logging else {
        return Ok(Some(Arc::new(gateway)));
    };
    let handle = LoggingHandle {
        state: Arc::clone(log),
        correlation: Arc::default(),
        deferred: Arc::default(),
    };
    let binding = MessagesLog {
        logging: handle,
        superseded: Arc::default(),
    };
    gateway
        .bind_logging(binding)
        .map(Some)
        .map_err(|error| class_failure(&plain_error(&error.message)))
}
fn raised(failure: MessagesFailure) -> Error {
    Error::Raised(Box::new(RaisedException {
        class: failure.class,
        message: failure.message,
        status: failure.status,
        kind: None,
        param: None,
        code: None,
    }))
}
async fn send(
    dispatch: &dyn MessagesDispatcher,
    request: &InterceptorRequest<'_>,
    fields: RequestMap,
) -> Result<Answer, Error> {
    let mut bound: MessagesNativeRequest =
        converted(fields).map_err(|class| Error::Classified(Box::new(class)))?;
    bound.api_key = request.api_key.cloned();
    bound.presanitized = true;
    let mut forwarded = request.kwargs.clone();
    forwarded.shift_remove("is_async");
    bound.container = forwarded.shift_remove("container");
    let input = MessagesDispatchInput {
        request: Some(bound),
        forwarded,
        settings: CallSettings::default(),
    };
    match dispatch.dispatch(input).await.map_err(raised)?.result {
        ResultKind::Mock(message) => Ok(Answer::Response(
            converted(message).map_err(|class| Error::Classified(Box::new(class)))?,
        )),
        ResultKind::Native(answer) => Ok(*answer),
        ResultKind::Chat(chat) => Ok(dispatch.chat(*chat).await.map_err(raised)?.answer),
        ResultKind::Mcp(_) | ResultKind::Responses(_) => Err(raised(MessagesFailure::plain(
            "unsupported Messages dispatch".to_owned(),
        ))),
    }
}

use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_mcp_selection::tools::should_use_mcp_gateway;
use betterlite_core::operation::chat::{
    ChatCall, ChatCallInput, ChatCompletionAnswer, ChatFailure, ChatResult, ChatStreamAnswer,
    TextCallMode,
};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::ChatEndpoint;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::{CallError, field_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::request::dispatch_model_id;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::ports::ProviderLookup;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Deadline;

use crate::routes::chat::streaming::ChatCalls;

use super::Client;
use super::plain_error;
use crate::app::inference::router_completion::chat_target::ChatTarget;

pub(in crate::app::inference) fn for_tools(
    picker: &ChatTarget,
    request: &RequestMap,
    caller: Option<&UserAPIKeyAuth>,
) -> Result<Option<ChatTarget>, CallError> {
    let skip = matches!(request.get("_skip_mcp_handler"), Some(Json::Bool(true)));
    let (false, Some(key), Some(Json::List(tools))) = (skip, caller, request.get("tools")) else {
        return Ok(None);
    };
    if !tools.iter().any(|tool| {
        matches!(tool, Json::Object(fields) if fields.contains_key("server_url"))
            && transcode(tool).is_ok_and(|config| should_use_mcp_gateway(&[config]))
    }) {
        return Ok(None);
    }
    let area =
        (picker.client.mcp.lookup_area)().map_err(|error| plain_error(&error.to_string()))?;
    let server = area.oauth.route_auth.state.get().and_then(Weak::upgrade);
    let state = server.ok_or_else(|| plain_error("MCP server unavailable"))?;
    let mut scoped = Client::over_calls(&state, Arc::clone(&picker.client.calls));
    scoped.mcp.key = Some(Arc::new(key.clone()));
    let client = Arc::new(scoped);
    let (rows, leg) = (Arc::clone(&picker.rows), picker.leg);
    Ok(Some(ChatTarget { client, rows, leg }))
}

pub struct SdkAsyncTarget {
    pub(crate) client: Arc<Client>,
}

pub struct SdkBlockingTarget {
    pub(crate) client: Arc<Client>,
}

#[derive(Clone, Copy)]
pub(crate) enum Attempt {
    Call,
    Retry,
}

#[derive(Clone, Copy)]
pub(crate) enum CallKind {
    AsyncCall,
    AsyncRetry,
    BlockingCall,
    BlockingRetry,
}

// how a target finds the one deployment its B5656 dispatch holds for a request
pub(crate) trait DeploymentPick: Send + Sync {
    fn client(&self) -> &Client;

    fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError>;
}

pub(crate) fn resolve_deployment(
    client: &Client,
    request: &RequestMap,
) -> Result<ChatDeployment, CallError> {
    let Some(Json::Text(model)) = request.get("model") else {
        return Err(field_error("model", "a string"));
    };
    client
        .deployment(&ProviderLookup {
            model,
            api_base: None,
            api_key: None,
            custom_llm_provider: None,
        })
        .map_err(|error| client.deployment_error(model, error))
}

async fn dispatch<T>(
    target: &T,
    request: RequestMap,
    logging: Option<&LoggingHandle>,
    attempt: Attempt,
) -> Result<CallOutcome, CallError>
where
    T: CallTarget,
{
    match attempt {
        Attempt::Call => target.call(request, logging).await,
        Attempt::Retry => target.retry(request, logging).await,
    }
}

pub(crate) async fn call_target<T>(
    target: &T,
    request: RequestMap,
    logging: Option<&LoggingHandle>,
    kind: CallKind,
) -> Result<CallOutcome, CallError>
where
    T: DeploymentPick,
{
    let client = target.client();
    let mut deployment = target.pick(&request)?;
    // the SDK dispatch keys a router attempt by its model_info.id, so the one-deployment dispatch answers to it
    deployment.model_id = dispatch_model_id(&request, &deployment.model_id);
    let deadline = Deadline(deployment.timeout);
    let bridge = client.bridge();
    let calls = headed_calls(&client.calls, &request);
    let inner = client.target(deployment, &bridge, &deadline, calls)?;
    let attempt = match kind {
        CallKind::AsyncCall | CallKind::BlockingCall => Attempt::Call,
        CallKind::AsyncRetry | CallKind::BlockingRetry => Attempt::Retry,
    };
    match kind {
        CallKind::AsyncCall | CallKind::AsyncRetry => {
            let completion = AsyncCompletionTarget {
                inner,
                callbacks: &[],
                fake_stream: client.runtime.as_ref(),
            };
            dispatch(&completion, request, logging, attempt).await
        }
        CallKind::BlockingCall | CallKind::BlockingRetry => {
            dispatch(&inner, request, logging, attempt).await
        }
    }
}

// the SDK's chat body leaves the caller's headers out, so each provider request carries them in its header passthrough
fn headed_calls(calls: &Arc<ChatCalls>, request: &RequestMap) -> Arc<dyn ChatCall> {
    let mut headers = Vec::new();
    for name in ["headers", "extra_headers"] {
        if let Some(Json::Object(entries)) = request.get(name) {
            headers.push((name, entries.clone()));
        }
    }
    let inner = Arc::clone(calls);
    Arc::new(HeaderedCalls { inner, headers })
}

struct HeaderedCalls {
    inner: Arc<ChatCalls>,
    headers: Vec<(&'static str, RequestMap)>,
}

impl HeaderedCalls {
    fn headed(&self, request: &ChatRequest) -> Result<ChatRequest, ChatFailure> {
        let mut headed = request.clone();
        for (name, entries) in &self.headers {
            // ChatRequest keeps an ordered header map as its JSON text
            let text = serde_json::to_string(entries).and_then(serde_json::to_value);
            let value = text.map_err(|error| ChatFailure::Internal {
                message: error.to_string(),
            })?;
            headed.passthrough.insert((*name).to_owned(), value);
        }
        Ok(headed)
    }
}

#[async_trait]
impl ChatCall for HeaderedCalls {
    fn prepare(&self, request: &ChatRequest) -> Result<ControlOptions, ChatFailure> {
        self.inner.prepare(request)
    }

    async fn complete(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatCompletionAnswer, ChatFailure> {
        let request = self.headed(call.request)?;
        let headed = ChatCallInput {
            request: &request,
            ..call
        };
        self.inner.complete(headed, control).await
    }

    async fn stream(
        &self,
        call: ChatCallInput<'_>,
        control: ControlOptions,
    ) -> Result<ChatStreamAnswer, ChatFailure> {
        let request = self.headed(call.request)?;
        let headed = ChatCallInput {
            request: &request,
            ..call
        };
        self.inner.stream(headed, control).await
    }

    fn endpoint(&self, deployment: &ChatDeployment) -> ChatEndpoint {
        self.inner.endpoint(deployment)
    }

    async fn text(
        &self,
        call: ChatCallInput<'_>,
        mode: TextCallMode,
    ) -> Result<ChatResult, ChatFailure> {
        let request = self.headed(call.request)?;
        let headed = ChatCallInput {
            request: &request,
            ..call
        };
        self.inner.text(headed, mode).await
    }
}

#[async_trait]
impl CallTarget for SdkAsyncTarget {
    fn name(&self) -> &'static str {
        "acompletion"
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        call_target(self, request, logging, CallKind::AsyncCall).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        call_target(self, request, logging, CallKind::AsyncRetry).await
    }
}

#[async_trait]
impl CallTarget for SdkBlockingTarget {
    fn name(&self) -> &'static str {
        "completion"
    }

    async fn call(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        call_target(self, request, logging, CallKind::BlockingCall).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        call_target(self, request, logging, CallKind::BlockingRetry).await
    }
}

impl DeploymentPick for SdkAsyncTarget {
    fn client(&self) -> &Client {
        &self.client
    }

    fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError> {
        resolve_deployment(&self.client, request)
    }
}

impl DeploymentPick for SdkBlockingTarget {
    fn client(&self) -> &Client {
        &self.client
    }

    fn pick(&self, request: &RequestMap) -> Result<ChatDeployment, CallError> {
        resolve_deployment(&self.client, request)
    }
}

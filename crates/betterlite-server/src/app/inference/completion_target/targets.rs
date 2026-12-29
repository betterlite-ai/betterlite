use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::{CallError, field_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::request::dispatch_model_id;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_sdk::completion_request::ports::ProviderLookup;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Deadline;

use crate::app::mcp::llm_tools::McpLlmTools;
use crate::routes::chat::streaming::ChatCalls;

use super::Client;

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

pub(in crate::app::inference) fn attempt_mcp(
    client: &Client,
    timeout: Duration,
    caller: Option<&UserAPIKeyAuth>,
) -> McpLlmTools<Json> {
    let mut mcp = client.mcp.clone();
    mcp.key = caller.cloned().map(Arc::new);
    mcp.timeout = timeout;
    mcp
}

pub(crate) async fn call_target<T>(
    target: &T,
    request: RequestMap,
    logging: Option<&LoggingHandle>,
    kind: CallKind,
    caller: Option<&UserAPIKeyAuth>,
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
    let calls = Arc::<ChatCalls>::clone(&client.calls);
    let mcp = attempt_mcp(client, deployment.timeout, caller);
    let mut inner = client.target(deployment, &bridge, &deadline, calls)?;
    inner.mcp = &mcp;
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
        call_target(self, request, logging, CallKind::AsyncCall, None).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        call_target(self, request, logging, CallKind::AsyncRetry, None).await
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
        call_target(self, request, logging, CallKind::BlockingCall, None).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        call_target(self, request, logging, CallKind::BlockingRetry, None).await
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

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::operation::chat::ChatCall;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::{CallError, field_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::completion_call::target_async::AsyncCompletionTarget;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Deadline;

use super::Client;

pub struct SdkAsyncTarget {
    pub(crate) client: Arc<Client>,
}

pub struct SdkBlockingTarget {
    pub(crate) client: Arc<Client>,
}

#[derive(Clone, Copy)]
enum Attempt {
    Call,
    Retry,
}

#[derive(Clone, Copy)]
enum Mode {
    Async,
    Blocking,
}

fn resolve_deployment(client: &Client, request: &RequestMap) -> Result<ChatDeployment, CallError> {
    let Some(Json::Text(model)) = request.get("model") else {
        return Err(field_error("model", "a string"));
    };
    client.deployment(model).map_err(CallError::from)
}

async fn dispatch<T: CallTarget>(
    target: &T,
    request: RequestMap,
    logging: Option<&LoggingHandle>,
    attempt: Attempt,
) -> Result<CallOutcome, CallError> {
    match attempt {
        Attempt::Call => target.call(request, logging).await,
        Attempt::Retry => target.retry(request, logging).await,
    }
}

async fn call_target(
    client: &Client,
    request: RequestMap,
    logging: Option<&LoggingHandle>,
    mode: Mode,
    attempt: Attempt,
) -> Result<CallOutcome, CallError> {
    let deployment = resolve_deployment(client, &request)?;
    let deadline = Deadline(deployment.timeout);
    let bridge = client.bridge();
    let calls: Arc<dyn ChatCall> = Arc::clone(&client.calls);
    let inner = client.target(deployment, &bridge, &deadline, calls)?;
    match mode {
        Mode::Async => {
            let target = AsyncCompletionTarget {
                inner,
                callbacks: &[],
                fake_stream: client.runtime.as_ref(),
            };
            dispatch(&target, request, logging, attempt).await
        }
        Mode::Blocking => dispatch(&inner, request, logging, attempt).await,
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
        call_target(&self.client, request, logging, Mode::Async, Attempt::Call).await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        call_target(&self.client, request, logging, Mode::Async, Attempt::Retry).await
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
        call_target(
            &self.client,
            request,
            logging,
            Mode::Blocking,
            Attempt::Call,
        )
        .await
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        call_target(
            &self.client,
            request,
            logging,
            Mode::Blocking,
            Attempt::Retry,
        )
        .await
    }
}

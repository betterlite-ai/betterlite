use std::pin::pin;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_loop::records::{ChatMcpLoopResult, CompletionTransport};
use betterlite_core::api::chat_mcp_plans::records::InitialCall;
use betterlite_openai::chat::execution::ChatError;
use futures_util::future::{Either, select};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::{CallError, plain_error};
use crate::call_wrapper::state::LoggingHandle;
use crate::call_wrapper::target::CallTarget;
use crate::completion_call::error::CompletionCallError;

use super::outcome::convert_outcome;

pub(super) type TargetResponse = Result<CallOutcome, CallError>;
pub(super) type TargetRequest = (RequestMap, oneshot::Sender<TargetResponse>);

pub(super) struct TargetProxy {
    pub(super) requests: mpsc::Sender<TargetRequest>,
}

pub(super) async fn drive_target_task(
    mut task: JoinHandle<Result<CallOutcome, CompletionCallError>>,
    mut receiver: mpsc::Receiver<TargetRequest>,
    target: &dyn CallTarget,
) -> Result<CallOutcome, CompletionCallError> {
    loop {
        let incoming = match select(&mut task, pin!(receiver.recv())).await {
            Either::Left((result, _)) => {
                return result.map_err(|source| CompletionCallError::McpTask { source })?;
            }
            Either::Right((message, _)) => message,
        };
        let Some((request, response)) = incoming else {
            return task
                .await
                .map_err(|source| CompletionCallError::McpTask { source })?;
        };
        let result = match select(&mut task, target.call(request, None)).await {
            Either::Left((finished, _)) => {
                return finished.map_err(|source| CompletionCallError::McpTask { source })?;
            }
            Either::Right((outcome, _)) => outcome,
        };
        let _send_error = response.send(result);
    }
}

#[async_trait]
impl CallTarget for TargetProxy {
    fn name(&self) -> &'static str {
        "mcp-loop-proxy"
    }

    async fn call(&self, request: RequestMap, _logging: Option<&LoggingHandle>) -> TargetResponse {
        let (response, receive) = oneshot::channel();
        self.requests
            .send((request, response))
            .await
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?;
        receive
            .await
            .map_err(|error| CallError::from(plain_error(&error.to_string())))?
    }

    async fn retry(&self, request: RequestMap, logging: Option<&LoggingHandle>) -> TargetResponse {
        self.call(request, logging).await
    }
}

// The loop's transport asks the same calling target for its follow-up model call.
pub(super) struct TargetTransport<'target> {
    pub(super) target: &'target dyn CallTarget,
    pub(super) failure: Mutex<Option<CompletionCallError>>,
}

#[async_trait]
impl CompletionTransport for TargetTransport<'_> {
    async fn complete(
        &self,
        call: &InitialCall,
    ) -> Result<ChatMcpLoopResult<'static>, ChatMcpError> {
        let encoded = serde_json::to_value(call)?;
        let request: RequestMap = serde_json::from_value(encoded)?;
        match self.target.call(request, None).await {
            Ok(outcome) => convert_outcome(outcome),
            Err(error) => {
                if let Ok(mut slot) = self.failure.lock() {
                    *slot = Some(CompletionCallError::Call(error));
                }
                Err(ChatMcpError::Completion(ChatError::Timeout))
            }
        }
    }
}

use betterlite_guardrails::cato::error::ModelStreamError;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::presidio_streams::StreamEvent;
use betterlite_guardrails::presidio_streams::assembly::StreamAssembly;
use betterlite_guardrails::tool_permission_responses::buffer_overflow::StreamBufferLimits;
use betterlite_guardrails::tool_permission_responses::error::ResponseToolError;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use betterlite_guardrails::tool_permission_responses::streaming::streaming_iterator_hook;
use tokio::sync::mpsc::{Receiver, Sender};

use super::live::LiveGuardrail;

pub struct ToolStream<'call> {
    pub limits: StreamBufferLimits,
    pub services: &'call StreamServices<'call>,
    pub input: Receiver<StreamItem>,
    pub output: Sender<StreamItem>,
}

pub struct PresidioStream<'call, A> {
    pub data: &'call mut Object,
    pub assembly: &'call A,
    pub input: Receiver<Result<StreamEvent, ModelStreamError>>,
    pub output: Sender<StreamEvent>,
}

pub enum StreamCall<'call, A> {
    ToolPermission(ToolStream<'call>),
    Presidio(PresidioStream<'call, A>),
}

pub(super) fn tool_failure(error: ResponseToolError) -> GuardrailFailure {
    match error {
        ResponseToolError::Guardrail(failure) => failure,
        other @ (ResponseToolError::Assembly(_)
        | ResponseToolError::Sse(_)
        | ResponseToolError::Json(_)) => GuardrailFailure::Http {
            status: 500,
            detail: other.to_string(),
        },
    }
}

impl LiveGuardrail {
    #[must_use]
    // A class with no iterator hook leaves the caller's channels untouched.
    pub async fn streaming_iterator<'call, A>(
        &self,
        stream: StreamCall<'call, A>,
    ) -> Result<Option<StreamCall<'call, A>>, GuardrailFailure>
    where
        A: StreamAssembly,
    {
        match (self, stream) {
            (Self::ToolPermission(guard), StreamCall::ToolPermission(tool)) => {
                streaming_iterator_hook(guard, tool.limits, tool.services, tool.input, tool.output)
                    .await
                    .map_err(tool_failure)?;
            }
            (Self::Presidio(guard), StreamCall::Presidio(mut pii)) => {
                guard
                    .streaming_iterator(pii.data, pii.assembly, &mut pii.input, &pii.output)
                    .await?;
            }
            (Self::ToolPermission(_), StreamCall::Presidio(_))
            | (Self::Presidio(_), StreamCall::ToolPermission(_)) => {
                return Err(GuardrailFailure::Other(
                    "incompatible guardrail stream".to_owned(),
                ));
            }
            (
                Self::ToolPolicy(_)
                | Self::Compression
                | Self::SemanticGuard(_)
                | Self::Typesafe(_)
                | Self::Xecguard(_)
                | Self::VigilGuard(_),
                original,
            ) => return Ok(Some(original)),
        }
        Ok(None)
    }
}

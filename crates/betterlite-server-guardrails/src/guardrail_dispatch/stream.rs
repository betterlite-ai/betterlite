use betterlite_guardrails::cato::error::ModelStreamError;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::presidio_streams::StreamEvent;
use betterlite_guardrails::tool_permission_responses::buffer_overflow::StreamBufferLimits;
use betterlite_guardrails::tool_permission_responses::error::ResponseToolError;
use betterlite_guardrails::tool_permission_responses::stream_services::StreamServices;
use tokio::sync::mpsc::{Receiver, Sender};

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

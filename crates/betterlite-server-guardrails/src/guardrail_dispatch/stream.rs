use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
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

// The key is the map form the stream wrapper's IteratorCall carries
pub struct VendorStream<'call> {
    pub key: &'call UserApiKey,
    pub data: &'call mut Object,
    pub input: Receiver<StreamItem>,
    pub output: Sender<StreamItem>,
}

pub enum StreamCall<'call, A> {
    ToolPermission(ToolStream<'call>),
    Presidio(PresidioStream<'call, A>),
    Vendor(VendorStream<'call>),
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

use std::sync::PoisonError;

use betterlite_core::api::messages_chat_call::error::MessagesChatCallError;
use betterlite_core::api::messages_chat_prepare::prepare::PrepareError;

use crate::sdk_http::error::SdkHttpError;
use crate::sdk_http::native;
use crate::sdk_http::result::Failure;

use super::RunOutcome;
use super::execution::Run;
use super::port::Port;

// The client-side error the wrapper re-raises unchanged, as handler.py does
const ANTHROPIC_ERROR: &str = "AnthropicContextManagementError";

pub(super) fn refused(
    run: &Run,
    error: MessagesChatCallError<SdkHttpError>,
    port: &Port<'_>,
) -> Result<RunOutcome, SdkHttpError> {
    let failure = match error {
        MessagesChatCallError::Preparation(PrepareError::Context(context)) => Failure {
            class: String::from(ANTHROPIC_ERROR),
            status: context.status_code,
            kind: None,
            param: None,
            code: None,
            message: context.message,
        },
        MessagesChatCallError::Completion(_) => {
            let captured = port
                .failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let Some(response) = captured else {
                return Err(SdkHttpError::Invalid(String::from(
                    "the completion failed outside a provider answer",
                )));
            };
            native::failure(&run.request.model, &response)?
        }
        other @ (MessagesChatCallError::Arguments(_)
        | MessagesChatCallError::Preparation(_)
        | MessagesChatCallError::Output(_)
        | MessagesChatCallError::StreamTranslation
        | MessagesChatCallError::ResponseTranslation) => {
            return Err(SdkHttpError::Invalid(format!(
                "the messages handler failed outside the completion: {other}"
            )));
        }
    };
    Ok(RunOutcome {
        is_async: run.is_async,
        response: None,
        stream: None,
        failure: Some(failure),
    })
}

use crate::messages_call::MessagesCallError;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_execute::dispatch::{
    MessagesBaseLlmException, MessagesDispatchOutcome,
};
use betterlite_core::api::messages_native_execute::error::RaisedException;
use thiserror::Error;

#[derive(Debug, Error)]
pub(super) enum GatewayEntryError {
    #[error("native provider failure: {}", .0.message)]
    Native(Box<NativeMessagesFailure>),
    #[error(transparent)]
    Classified(#[from] MessagesCallError),
}

pub(super) fn failure_outcome(
    error: GatewayEntryError,
) -> Result<MessagesDispatchOutcome, MessagesCallError> {
    match error {
        GatewayEntryError::Native(failure)
            if matches!(
                failure.class.as_str(),
                "Exception" | "BaseLLMException" | "EdenAIException"
            ) =>
        {
            Ok(MessagesDispatchOutcome::BaseLlmException(
                MessagesBaseLlmException {
                    status_code: failure.status.unwrap_or(500_u16),
                    message: failure.message,
                },
            ))
        }
        GatewayEntryError::Native(failure) => {
            Ok(MessagesDispatchOutcome::Raised(RaisedException {
                class: failure.class,
                message: failure.message,
                status: failure.status,
                kind: failure.kind,
                param: failure.param,
                code: failure.code,
            }))
        }
        GatewayEntryError::Classified(classified) => {
            let MessagesCallError::Call(failure) = classified else {
                return Err(classified);
            };
            Ok(MessagesDispatchOutcome::Raised(RaisedException {
                class: failure
                    .error_type
                    .unwrap_or_else(|| String::from("InternalServerError")),
                message: failure.message,
                status: failure.status,
                kind: None,
                param: failure.param,
                code: None,
            }))
        }
    }
}

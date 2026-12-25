use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelError;
use betterlite_core::api::fine_tuning_create::FineTuningCreateError;
use betterlite_core::api::fine_tuning_read::FineTuningReadError;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::facts::ProviderErrorFacts;
use betterlite_error::status::status_error_class;
use betterlite_provider::api::fine_tuning_dispatch::error::FineTuningDispatchError;
use betterlite_provider::api::fine_tuning_dispatch::provider_error::error_message;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use thiserror::Error;

use crate::api::proxy_endpoint_support::CaughtException;

// LiteLLM answers an unsupported provider with a BadRequestError
const UNSUPPORTED_STATUS: u16 = 400;

// What a fine-tuning executor's own steps raised, before the router reads it as an exception.
#[derive(Debug, Error)]
pub(super) enum ServiceFailure {
    #[error("{message}")]
    Arguments { message: String },
    #[error(transparent)]
    Create(FineTuningCreateError<FineTuningDispatchError>),
    #[error(transparent)]
    Read(FineTuningReadError<FineTuningDispatchError>),
    #[error(transparent)]
    Cancel(FineTuningCancelError<FineTuningDispatchError>),
    #[error(transparent)]
    Encode(ResponseRewriteError),
}

impl ServiceFailure {
    // a provider answer becomes the class exception_type maps its status to, so the router retries a 500 and the route keeps a 404; any other failure is a bare Exception
    pub(super) fn generic(&self, provider: &str) -> GenericError {
        let (status, message) = self.status_and_message();
        let facts = ProviderErrorFacts {
            status_code: status,
            status_code_is_synthesized: false,
            message: None,
            body: None,
            headers: None,
            response: None,
            litellm_response_headers: None,
            request: None,
        };
        let class = status_error_class(&facts, &message, provider, None, Some(provider.to_owned()))
            .unwrap_or_else(|| plain_error(&message));
        GenericError::from(class)
    }

    fn status_and_message(&self) -> (Option<u16>, String) {
        match self {
            Self::Create(FineTuningCreateError::Dispatch(error))
            | Self::Read(FineTuningReadError::Dispatch(error))
            | Self::Cancel(FineTuningCancelError::Dispatch(error)) => provider_answer(error),
            Self::Create(FineTuningCreateError::Unsupported { .. })
            | Self::Read(
                FineTuningReadError::UnsupportedList { .. }
                | FineTuningReadError::UnsupportedRetrieve { .. },
            )
            | Self::Cancel(FineTuningCancelError::Unsupported { .. }) => {
                (Some(UNSUPPORTED_STATUS), self.to_string())
            }
            Self::Arguments { .. }
            | Self::Encode(_)
            | Self::Create(
                FineTuningCreateError::Timeout(_)
                | FineTuningCreateError::Data(_)
                | FineTuningCreateError::Secret(_),
            )
            | Self::Read(
                FineTuningReadError::Timeout(_)
                | FineTuningReadError::Decode(_)
                | FineTuningReadError::Page { .. }
                | FineTuningReadError::Secret(_),
            )
            | Self::Cancel(FineTuningCancelError::Timeout(_) | FineTuningCancelError::Secret(_)) => {
                (None, self.to_string())
            }
        }
    }
}

// the provider's own status and error message; a failure before or after the exchange has no status
fn provider_answer(error: &FineTuningDispatchError) -> (Option<u16>, String) {
    match error {
        FineTuningDispatchError::Provider { status, body, .. } => {
            (Some(*status), error_message(body))
        }
        FineTuningDispatchError::Body { .. }
        | FineTuningDispatchError::Encode { .. }
        | FineTuningDispatchError::Decode { .. }
        | FineTuningDispatchError::Url { .. }
        | FineTuningDispatchError::Header { .. }
        | FineTuningDispatchError::Transport { .. }
        | FineTuningDispatchError::MissingOpenAiKey
        | FineTuningDispatchError::MissingAzureBase
        | FineTuningDispatchError::MissingAzureKey
        | FineTuningDispatchError::VertexCredentials { .. }
        | FineTuningDispatchError::VertexTuning { .. }
        | FineTuningDispatchError::JobId(_) => (None, error.to_string()),
    }
}

// the route's builders refuse the merged arguments with the validation text pydantic would raise
impl From<CaughtException<'_>> for ServiceFailure {
    fn from(caught: CaughtException<'_>) -> Self {
        let message = match caught {
            CaughtException::Http(failure) => failure.detail,
            CaughtException::Proxy(exception) => exception.message,
            CaughtException::Failure(facts) => facts.message.to_owned(),
        };
        Self::Arguments { message }
    }
}

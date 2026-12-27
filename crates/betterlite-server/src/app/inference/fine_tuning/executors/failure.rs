use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::facts::ProviderErrorFacts;
use betterlite_error::status::status_error_class;
use betterlite_provider::api::fine_tuning_dispatch::failure::{
    FailureView, TuningFailure, failure_view,
};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use thiserror::Error;

use crate::api::proxy_endpoint_support::CaughtException;

// What a fine-tuning executor's own steps raised, before the router reads it as an exception.
#[derive(Debug, Error)]
pub(super) enum ServiceFailure {
    #[error("{message}")]
    Arguments { message: String },
    #[error(transparent)]
    Tuning(TuningFailure),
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

    // the status and message the SDK raises for the same failure, as the provider crate decides them once
    fn status_and_message(&self) -> (Option<u16>, String) {
        match self {
            Self::Tuning(failure) => match failure_view(failure) {
                FailureView::Class(raised) => (raised.status, raised.message),
                FailureView::ValueError(message) => (None, message),
            },
            Self::Arguments { .. } | Self::Encode(_) => (None, self.to_string()),
        }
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

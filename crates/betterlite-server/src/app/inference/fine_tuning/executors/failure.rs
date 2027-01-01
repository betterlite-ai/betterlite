use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::error::details::{ApiDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_provider::api::fine_tuning_dispatch::error::ResponseOrigin;
use betterlite_provider::api::fine_tuning_dispatch::failure::{
    FailureView, TuningFailure, failure_view,
};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use thiserror::Error;

use crate::api::proxy_endpoint_support::CaughtException;

// What a fine-tuning executor's own steps raised, before the router reads it as an exception.
#[derive(Debug, Error)]
pub(crate) enum ServiceFailure {
    #[error("{message}")]
    Arguments { message: String },
    #[error("the list argument {name} is invalid: {source}")]
    Keyword {
        name: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error(transparent)]
    Tuning(TuningFailure),
    #[error(transparent)]
    Encode(ResponseRewriteError),
}

impl ServiceFailure {
    pub(crate) fn generic(&self, provider: &str) -> GenericError {
        let Self::Tuning(failure) = self else {
            return GenericError::from(plain_error(&self.to_string()));
        };
        let raised = match failure_view(failure) {
            FailureView::Class(raised) => raised,
            FailureView::ValueError(message) => return GenericError::from(plain_error(&message)),
        };
        let (Some(status), Some(response)) = (raised.status, raised.response) else {
            return GenericError::from(plain_error(&raised.message));
        };
        let fields = response.sdk_fields();
        let context = ErrorContext {
            message: raised.message,
            model: response.model.clone(),
            provider: Some(provider.to_owned()),
            max_retries: None,
            num_retries: None,
            body_type: fields.and_then(|data| text_of(data, "type")),
            body_param: fields.and_then(|data| text_of(data, "param")),
            body_code: fields.and_then(|data| text_of(data, "code")),
        };
        // PermissionDenied checks deployment count without selecting AuthenticationErrorRetries.
        let class = match response.provider {
            None => ErrorClass::BadRequest(Box::new(ResponseDetails::from(context))),
            Some((ResponseOrigin::Sdk, _)) if matches!(status, 401 | 403) => {
                ErrorClass::PermissionDenied(Box::new(ResponseDetails::with_status(
                    context,
                    Some(status),
                )))
            }
            Some((ResponseOrigin::Sdk | ResponseOrigin::Vertex, _)) => {
                ErrorClass::Api(Box::new(ApiDetails { status, context }))
            }
        };
        GenericError::from(class).with_response_headers(response.headers.into_iter().collect())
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

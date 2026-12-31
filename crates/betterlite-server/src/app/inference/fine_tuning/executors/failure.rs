use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::openai::body::OpenaiErrorBody;
use betterlite_error::openai::{OpenaiExceptionInput, map_openai_sdk_status};
use betterlite_provider::api::fine_tuning_dispatch::failure::{
    ClassResponse, FailureView, TuningFailure, failure_view,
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
        let class = provider_class(provider, status, raised.class, raised.message, &response);
        GenericError::from(class).with_response_headers(response.headers.into_iter().collect())
    }
}

fn provider_class(
    provider: &str,
    status: u16,
    name: &str,
    message: String,
    response: &ClassResponse,
) -> ErrorClass {
    let fields = response.sdk_fields();
    let kind = fields.and_then(|data| text_of(data, "type"));
    let param = fields.and_then(|data| text_of(data, "param"));
    let code = fields.and_then(|data| text_of(data, "code"));
    if name == "APIError" {
        // Vertex's HTTPStatusError has a status but no OpenAI retry family.
        let context = ErrorContext {
            message,
            provider: Some(provider.to_owned()),
            model: None,
            max_retries: None,
            num_retries: None,
            body_type: kind,
            body_param: param,
            body_code: code,
        };
        return ErrorClass::Api(Box::new(ApiDetails { status, context }));
    }
    map_openai_sdk_status(&OpenaiExceptionInput {
        model: response.model.clone().unwrap_or_default(),
        custom_llm_provider: provider.to_owned(),
        error_str: message,
        status_code: Some(status),
        status_code_is_synthesized: false,
        message: None,
        body: Some(OpenaiErrorBody {
            kind,
            param,
            code,
            message: None,
            error: None,
        }),
    })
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

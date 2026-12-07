use betterlite_core::api::decisions_send::error::visible_message;
use betterlite_core::api::responses_stream_primitives::error_fields::StreamErrorObject;
use betterlite_core::api::responses_stream_primitives::failure::{
    map_stream_error_to_exception, mid_stream_fallback_eligible,
};
use betterlite_error::error::details::{MidStreamFallbackDetails, MidStreamStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::StreamState;
use crate::responses::convert::ErrorPayload;

impl StreamState {
    // the error and response.failed events become the exception LiteLLM maps them to
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn failure(&self, value: &Json, kind: &str) -> ErrorPayload {
        let fields = match value {
            Json::Object(fields) => Some(fields),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        };
        let error = match kind {
            "error" => fields.and_then(|map| object(map.get("error"))),
            "response.failed" => fields
                .and_then(|map| object(map.get("response")))
                .and_then(|response| object(response.get("error"))),
            _ => None,
        };
        let mapping = error.cloned().unwrap_or_default();
        let class = map_stream_error_to_exception(
            StreamErrorObject::Mapping(&mapping),
            &self.setup.model,
            &self.setup.custom_llm_provider,
            &self.redactor,
        );
        self.payload(&class)
    }

    // a stream that ends without a terminal event raises, or falls back before any output started
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn ended_early(&self) -> Result<Option<String>, ErrorPayload> {
        if self.terminal {
            return Ok(None);
        }
        let provider = if self.setup.custom_llm_provider.is_empty() {
            "provider"
        } else {
            &self.setup.custom_llm_provider
        };
        let message = format!(
            "{provider} closed the responses stream before any terminal event (response.completed, response.incomplete or response.failed)"
        );
        let class = ErrorClass::ApiConnection(Box::new(self.context(message)));
        if self.progress.output_started {
            return Err(ErrorPayload::from_class(&class, &self.setup));
        }
        let fallback = self.fallback(&class, 500, String::new());
        Err(ErrorPayload::from_class(&fallback, &self.setup))
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) fn transport_failure(&self, message: &str) -> ErrorPayload {
        let class = ErrorClass::ApiConnection(Box::new(self.context(message.to_owned())));
        if self.progress.output_started {
            return Err(ErrorPayload::from_class(&class, &self.setup));
        }
        let fallback = self.fallback(&class, 503, String::new());
        ErrorPayload::from_class(&fallback, &self.setup)
    }

    // LiteLLM wraps an error event in MidStreamFallbackError when the class is fallback eligible
    #[cfg_attr(test, mutants::skip)]
    fn payload(&self, class: &ErrorClass) -> ErrorPayload {
        if !mid_stream_fallback_eligible(class, Some(class.metadata().status_code)) {
            return ErrorPayload::from_class(class, &self.setup);
        }
        let fallback = self.fallback(class, class.metadata().status_code, self.generated.clone());
        ErrorPayload::from_class(&fallback, &self.setup)
    }

    // MidStreamFallbackError: str(original), the original's status, and the content yielded so far
    #[cfg_attr(test, mutants::skip)]
    fn fallback(&self, original: &ErrorClass, status: u16, generated: String) -> ErrorClass {
        ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
            context: self.context(visible_message(original)),
            original_status: MidStreamStatus(status),
            generated_content: generated,
            is_pre_first_chunk: !self.progress.yielded_first,
        }))
    }

    #[cfg_attr(test, mutants::skip)]
    fn context(&self, message: String) -> ErrorContext {
        ErrorContext {
            message,
            model: Some(self.setup.model.clone()),
            provider: Some(self.setup.custom_llm_provider.clone()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        }
    }
}

#[cfg_attr(test, mutants::skip)]
const fn object(value: Option<&Json>) -> Option<&IndexMap<String, Json>> {
    match value {
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

use std::fmt::Display;

use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_vertex::studio_veo_operation::error::StudioVeoOperationError;

use super::Providers;

impl Providers {
    pub(super) fn failure<Cause>(
        &self,
        cause: Cause,
        kind: &str,
        status: Option<u16>,
    ) -> VideoRouterError
    where
        Cause: Display,
    {
        let message = self.state.redactor.redact_string(&cause.to_string());
        let raw = RawException {
            model: String::new(),
            custom_llm_provider: "gemini".to_owned(),
            error_str: message.clone(),
            status_code: status,
            status_code_is_synthesized: false,
            message: Some(message.clone()),
            body: None,
            exception_type: kind.to_owned(),
        };
        let class = dispatch(&DispatchInput::Raw(Box::new(raw)), &self.state.redactor);
        VideoRouterError::Mapped { class, message }
    }

    pub(super) fn operation_error(&self, error: &StudioVeoOperationError) -> VideoRouterError {
        let (kind, status) = match error {
            StudioVeoOperationError::Unsupported { .. } => ("NotImplementedError", None),
            StudioVeoOperationError::Provider { response, .. } => {
                ("HTTPStatusError", Some(response.status))
            }
            StudioVeoOperationError::Transport { .. } => ("RequestError", None),
            StudioVeoOperationError::ResponseTooLarge { .. }
            | StudioVeoOperationError::Json(_)
            | StudioVeoOperationError::MissingName
            | StudioVeoOperationError::NotComplete
            | StudioVeoOperationError::NoResponse
            | StudioVeoOperationError::NoSamples
            | StudioVeoOperationError::Url { .. }
            | StudioVeoOperationError::Usage(_) => ("ValueError", None),
        };
        self.failure(error, kind, status)
    }
}

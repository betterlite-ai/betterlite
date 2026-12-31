use super::{ChatOperation, OperationError, convert};
use crate::anthropic_dispatch::gateway::logging::{TracingSink, env};
use betterlite_logging::logging_pre_post::{
    args::AdditionalArgs,
    post_call::{PostCall, post_call},
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::request::is_credential_header;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use indexmap::IndexMap;
use std::fmt;
use std::sync::{Mutex, PoisonError};

// what _complete_xai's except block hands logging.post_call: the messages and the headers the request supplied
pub(super) struct Failure {
    input: Json,
    args: AdditionalArgs,
}

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Failure").finish_non_exhaustive()
    }
}

impl Failure {
    pub(super) fn new(chat: &ChatOperation) -> Result<Self, OperationError> {
        let supplied = if let Some(text) = &chat.request.text_headers {
            TextHeaders::public_values(&text.merged)
        } else {
            let mut caller = super::target::supplied_headers(chat)?;
            caller.retain(|name, _| !is_credential_header(&name.to_ascii_lowercase()));
            caller
        };
        Ok(Self {
            input: convert(&chat.request.messages)?,
            args: AdditionalArgs {
                headers: (!supplied.is_empty()).then_some(
                    supplied
                        .into_iter()
                        .map(|(name, value)| (name, Json::Text(value)))
                        .collect::<IndexMap<String, Json>>(),
                ),
                api_base: None,
                complete_input_dict: None,
                request_str: None,
                openai_sdk: None,
                passthrough: IndexMap::new(),
            },
        })
    }

    // post_call is synchronous, so the request's state is locked, posted on and released here
    pub(super) fn post(&self, error: &OperationError, logging: &Mutex<LoggingState>) {
        let Ok(redactor) = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH) else {
            return;
        };
        let post_env = env(&redactor, &TracingSink, Utc::now().fixed_offset());
        let original = if let OperationError::Provider { response } = error {
            str::from_utf8(&response.body).map_or_else(|_| error.to_string(), str::to_owned)
        } else {
            error.to_string()
        };
        let call = PostCall {
            original_response: Json::Text(original),
            input: self.input.clone(),
            additional_args: self.args.clone(),
        };
        let mut state = logging.lock().unwrap_or_else(PoisonError::into_inner);
        post_call(&mut state, &call, &post_env);
    }
}

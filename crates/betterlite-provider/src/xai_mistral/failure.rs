use super::{ChatOperation, OperationError, convert};
use crate::anthropic_dispatch::gateway::logging::{TracingSink, state};
use betterlite_logging::logging_pre_post::{
    args::AdditionalArgs,
    post_call::{PostCall, post_call},
};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use indexmap::IndexMap;
use std::fmt;
use tokio::sync::OnceCell;
use uuid::Uuid;

pub(super) struct Failure {
    model: String,
    input: Json,
    args: AdditionalArgs,
    pub(super) recorded: OnceCell<IndexMap<String, Json>>,
}

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Failure")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Failure {
    pub(super) fn new(chat: &ChatOperation, model: &str) -> Result<Self, OperationError> {
        let supplied = super::target::supplied_headers(chat)?;
        Ok(Self {
            model: model.to_owned(),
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
            recorded: OnceCell::new(),
        })
    }

    pub(super) fn post(&self, error: &OperationError) {
        let Ok(redactor) = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH) else {
            return;
        };
        let id = Uuid::new_v4().to_string();
        let Ok((mut log, env)) = state(
            &TracingSink,
            &redactor,
            &self.model,
            &id,
            Utc::now().fixed_offset(),
        ) else {
            return;
        };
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
        post_call(&mut log, &call, &env);
        drop(self.recorded.set(log.model_call_details));
    }
}

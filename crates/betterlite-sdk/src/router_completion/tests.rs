#![cfg(test)]

mod support;

mod acompletion_attempt;
mod acompletion_error;
mod acompletion_route;
mod acompletion_stream;
mod applied_chains;
mod batch_helpers;
mod completion_sync;
mod defaults_handling;
mod hidden_params;
mod prompt_calls;
mod stream_fallback_sync;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::ports::ApiBaseLookup;

pub(crate) struct TestLookup;

impl ApiBaseLookup for TestLookup {
    fn api_base(&self, _model: &str, litellm_params: &JsonObject) -> Option<String> {
        match litellm_params.get("api_base") {
            Some(Json::Text(base)) => Some(base.clone()),
            _ => None,
        }
    }
}

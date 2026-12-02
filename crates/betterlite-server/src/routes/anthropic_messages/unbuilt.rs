use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::messages_call::{CallFailure, MessagesCallError};

const ENTRY: &str = "anthropic_messages";

// B10246 replaces this with the production dispatch over B1118's entry and B1134's public call
pub(crate) struct UnbuiltDispatch;

#[async_trait]
impl MessagesDispatch for UnbuiltDispatch {
    async fn dispatch(&self, _data: JsonMap) -> Result<MessagesOutcome, MessagesCallError> {
        Err(MessagesCallError::Call(Box::new(CallFailure {
            status: Some(500),
            message: DispatchError::NotBuilt { entry: ENTRY }.to_string(),
            error_type: None,
            param: None,
            headers: BTreeMap::new(),
            timeout: None,
            cooldown: None,
        })))
    }
}

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::cost::prepare::BillingTokenCounter as _;
use betterlite_models::decisions::Json;
use betterlite_tokenizer::count::error::CountError;

use super::json::decision;
use crate::failure_hook::ports::{FailureTokenCounter, TokenCountError};
use crate::spend::estimates::counter::TokenizerCounter;

// LiteLLM's token_counter behind _estimate_dispatched_failure_usage, which only learns whether counting worked
pub struct TokenizerFailureCounter {
    pub counter: TokenizerCounter,
}

fn counted(count: Result<usize, CountError>) -> Result<i64, TokenCountError> {
    let tokens = count.map_err(|error| {
        tracing::debug!(%error, "the failed request's input tokens could not be counted");
        TokenCountError
    })?;
    i64::try_from(tokens).map_err(|_overflow| TokenCountError)
}

#[async_trait]
impl FailureTokenCounter for TokenizerFailureCounter {
    async fn count_text(&self, model: &str, text: &str) -> Result<i64, TokenCountError> {
        counted(self.counter.count_text(model, text).await)
    }

    async fn count_messages(
        &self,
        model: &str,
        messages: &[JsonValue],
    ) -> Result<i64, TokenCountError> {
        let converted: Vec<Json> = messages.iter().map(decision).collect();
        counted(self.counter.count_messages(model, &converted).await)
    }
}

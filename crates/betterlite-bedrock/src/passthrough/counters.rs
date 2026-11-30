use crate::converse_usage::transform::ReasoningTokenCounter;
use crate::pegasus::counter::TokenCounter;
use async_trait::async_trait;
use betterlite_streaming::collected_assembly::counter::{
    CollectedCounter, count_messages as count_collected_messages,
};
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message;
// The bundled cl100k_base engine answers Pegasus's chat counter at once, through LiteLLM's token_counter.
#[async_trait]
impl TokenCounter for CollectedCounter {
    async fn count_messages(&self, messages: &[Message]) -> Result<i64, CountError> {
        count_collected_messages(self, "", Some(messages))
    }

    async fn count_text(&self, text: &str) -> Result<i64, CountError> {
        i64::try_from(self.engine.encode(text)?.len()).map_err(|_conversion| CountError::Overflow)
    }
}
// LiteLLM's reasoning fallback counts token_counter(text=...), which lands on the same cl100k_base engine.
impl ReasoningTokenCounter for CollectedCounter {
    type Failure = CountError;

    fn count_reasoning_tokens(&self, text: &str) -> Result<i64, CountError> {
        i64::try_from(self.engine.encode(text)?.len()).map_err(|_conversion| CountError::Overflow)
    }
}

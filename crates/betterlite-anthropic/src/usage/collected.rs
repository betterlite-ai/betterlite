use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_tokenizer::engine::error::EngineError;

use super::ReasoningTokenCounter;

// LiteLLM's reasoning fallback counts through token_counter(text=...), which the collected counter encodes at once.
impl ReasoningTokenCounter for CollectedCounter {
    type Failure = EngineError;

    fn count_reasoning_tokens(&self, text: &str) -> Result<usize, EngineError> {
        self.engine.encode(text).map(|ids| ids.len())
    }
}

use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_tokenizer::engine::error::EngineError;

use super::ReasoningTokenCounter;

// LiteLLM's reasoning fallback counts through token_counter(text=...), which the collected counter encodes at once.
impl ReasoningTokenCounter for CollectedCounter {
    type Failure = EngineError;

    // the engine's encode length is pinned by betterlite-tokenizer's a_bare_engine_counts_a_text_in_one_poll, and no test in this package builds a CollectedCounter
    #[cfg_attr(test, mutants::skip)]
    fn count_reasoning_tokens(&self, text: &str) -> Result<usize, EngineError> {
        self.engine.encode(text).map(|ids| ids.len())
    }
}

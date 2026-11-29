use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::catalog::ModelCatalog;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::messages as tokenizer_messages;
use betterlite_tokenizer::count::messages::MessageParams;
use betterlite_tokenizer::count::request::Message;
use betterlite_tokenizer::engine::Engine;
use betterlite_tokenizer::engine::assets;
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_tokenizer::engine::tiktoken::{Encoding, TiktokenEngine};
use futures_util::FutureExt as _;

use crate::stream_usage_assembly::UsageTokenCounter;

// LiteLLM's token_counter normalises these passthrough model names to gpt-3.5-turbo, so every text count uses cl100k_base.
#[derive(Debug, Clone)]
pub struct CollectedCounter {
    pub engine: Engine,
}

impl CollectedCounter {
    #[must_use]
    pub fn bundled() -> Option<Self> {
        let vocabulary = assets::bundled(Encoding::Cl100kBase)?;
        let engine = TiktokenEngine::from_bpe_file(Encoding::Cl100kBase, &vocabulary).ok()?;
        Some(Self {
            engine: Engine::Tiktoken(Arc::new(engine)),
        })
    }
}

#[async_trait]
impl UsageTokenCounter for CollectedCounter {
    async fn count_response_text(&self, _model: &str, text: &str) -> Result<i64, CountError> {
        engine_count(&self.engine, text)
    }

    // The reasoning fallback calls token_counter(text=...) with no model, which also lands on cl100k_base.
    async fn count_text(&self, text: &str) -> Result<i64, CountError> {
        engine_count(&self.engine, text)
    }

    // token_counter(messages=None) raises in LiteLLM and the builder counts 0, so an error or an Ok(0) answer is the same count.
    async fn count_messages(
        &self,
        model: &str,
        messages: Option<&[Message]>,
    ) -> Result<i64, CountError> {
        count_messages(self, model, messages)
    }
}

// LiteLLM's token_counter walks the messages and then adds its reply-priming extra, and the bare engine answers both in one poll.
pub fn count_messages(
    counter: &CollectedCounter,
    model: &str,
    messages: Option<&[Message]>,
) -> Result<i64, CountError> {
    let Some(messages) = messages else {
        return Err(CountError::MissingInput);
    };
    let params = tokenizer_messages::message_params(model, &ModelCatalog::default());
    let includes_system = messages.iter().any(|message| message.role == "system");
    let walked = walked_message_tokens(&counter.engine, params, messages, includes_system);
    // the engine's text counter is ready at once, so a pending walk means the walk itself changed
    let Some(counted) = walked.now_or_never() else {
        return Err(CountError::Engine(EngineError::PoolClosed));
    };
    i64::try_from(counted?).map_err(|_conversion| CountError::Overflow)
}

async fn walked_message_tokens(
    engine: &Engine,
    params: MessageParams,
    messages: &[Message],
    includes_system: bool,
) -> Result<usize, CountError> {
    let walked = tokenizer_messages::count_messages(engine, params, messages).await?;
    let extra = tokenizer_messages::count_extra(engine, None, None, includes_system).await?;
    walked.checked_add(extra).ok_or(CountError::Overflow)
}

// token_counter(text=...) encodes the text alone, and both the counter's port and core's relay port answer from it.
pub fn engine_count(engine: &Engine, text: &str) -> Result<i64, CountError> {
    i64::try_from(engine.encode(text)?.len()).map_err(|_conversion| CountError::Overflow)
}

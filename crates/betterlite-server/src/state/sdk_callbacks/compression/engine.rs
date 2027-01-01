use std::sync::Arc;

use async_trait::async_trait;
use betterlite_compression::compress::{CompressError, CompressRequest, compress};
use betterlite_core::api::compression_interception::engine::{
    CompressionCall, CompressionEngine, CompressionOutput,
};
use betterlite_models::decisions::Json;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use serde_json::Number;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("the compression token counter could not be built")]
    Counter(#[source] Arc<CountError>),
    #[error("the messages could not be read for compression")]
    Messages(#[source] serde_json::Error),
    #[error("compress() failed")]
    Compress(#[source] CompressError),
}

// LiteLLM's hook calls litellm.compression.compress, which counts with token_counter and scores with BM25
pub struct TokenizerEngine {
    pub counter: Result<Counter, Arc<CountError>>,
}

#[async_trait]
impl CompressionEngine for TokenizerEngine {
    type Failure = EngineError;

    async fn compress(&self, call: &CompressionCall<'_>) -> Result<CompressionOutput, EngineError> {
        let counter = self
            .counter
            .as_ref()
            .map_err(|error| EngineError::Counter(Arc::clone(error)))?;
        let messages = serde_json::to_value(call.messages).map_err(EngineError::Messages)?;
        let request = CompressRequest {
            messages: messages.as_array().map(Vec::as_slice).unwrap_or_default(),
            model: call.model,
            call_type: <&'static str>::from(call.call_type),
            compression_trigger: call.compression_trigger,
            compression_target: call.compression_target,
        };
        let result = compress(&request, counter)
            .await
            .map_err(EngineError::Compress)?;
        Ok(CompressionOutput {
            messages: serde_json::to_value(&result.messages)
                .and_then(serde_json::from_value)
                .map_err(EngineError::Messages)?,
            tools: serde_json::to_value(&result.tools)
                .and_then(serde_json::from_value)
                .map_err(EngineError::Messages)?,
            original_tokens: Json::Number(Number::from(result.original_tokens)),
            compressed_tokens: Json::Number(Number::from(result.compressed_tokens)),
            cache: result.cache,
            skipped_reason: result.compression_skipped_reason,
        })
    }
}

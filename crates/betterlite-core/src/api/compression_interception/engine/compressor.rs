mod tests;

use async_trait::async_trait;
use betterlite_compression::compress::counting::TokenCounter;
use betterlite_compression::compress::{CompressError, CompressRequest, compress};
use betterlite_models::decisions::Json;
use serde_json::Number;
use thiserror::Error;

use super::{CompressionCall, CompressionEngine, CompressionOutput};

// litellm.compress over a token counter, ranking the turns with BM25 alone
pub struct Compressor<Counter> {
    pub counter: Counter,
}

#[derive(Debug, Error)]
pub enum CompressorError {
    #[error(transparent)]
    Compress(Box<CompressError>),
    #[error("the messages could not be converted for compress")]
    Convert(#[from] serde_json::Error),
    #[error(
        "compression_interception cannot score with the embedding model '{model}': betterlite has no SDK embedding call"
    )]
    EmbeddingModel { model: String },
}

#[async_trait]
impl<Counter> CompressionEngine for Compressor<Counter>
where
    Counter: TokenCounter,
{
    type Failure = CompressorError;

    async fn compress(
        &self,
        call: &CompressionCall<'_>,
    ) -> Result<CompressionOutput, CompressorError> {
        if let Some(model) = call.embedding_model {
            return Err(CompressorError::EmbeddingModel {
                model: model.to_owned(),
            });
        }
        let messages: Vec<_> =
            serde_json::to_value(call.messages).and_then(serde_json::from_value)?;
        let request = CompressRequest {
            messages: messages.as_slice(),
            model: call.model,
            call_type: <&str>::from(call.call_type),
            compression_trigger: call.compression_trigger,
            compression_target: call.compression_target,
        };
        let result = compress(&request, &self.counter)
            .await
            .map_err(|source| CompressorError::Compress(Box::new(source)))?;
        Ok(CompressionOutput {
            messages: serde_json::to_value(&result.messages).and_then(serde_json::from_value)?,
            tools: serde_json::to_value(&result.tools).and_then(serde_json::from_value)?,
            original_tokens: Json::Number(Number::from(result.original_tokens)),
            compressed_tokens: Json::Number(Number::from(result.compressed_tokens)),
            cache: result.cache,
            skipped_reason: result.compression_skipped_reason,
        })
    }
}

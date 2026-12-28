use base64::engine::general_purpose::STANDARD;
use base64::{DecodeError, Engine as _};
use betterlite_models::decisions::Json;
use betterlite_openai::embedding::EmbeddingVector;
use betterlite_router::semantic_embeddings::EmbeddedReply;
use serde::{Deserialize, Serialize};
use serde_json::Number;
use thiserror::Error;

use super::embedder::CallError;

#[derive(Deserialize)]
struct NestedVectors {
    embeddings: Vec<Vec<f64>>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Reply {
    pub(super) data: Vec<Vector>,
}

impl EmbeddedReply for Reply {
    fn first_embedding(&self) -> Option<Vec<f64>> {
        self.data.first().map(|row| row.embedding.clone())
    }
}

#[derive(Deserialize)]
struct WireVector {
    embedding: EmbeddingVector,
}

#[derive(Deserialize, Serialize)]
#[serde(try_from = "WireVector")]
pub(super) struct Vector {
    pub(super) embedding: Vec<f64>,
}

#[derive(Debug, Error)]
pub(super) enum VectorError {
    #[error("invalid embedding number")]
    Number,
    #[error("invalid base64 embedding")]
    Base64(#[from] DecodeError),
    #[error("incomplete FLOAT32 embedding")]
    Incomplete,
}

impl TryFrom<WireVector> for Vector {
    type Error = VectorError;

    fn try_from(row: WireVector) -> Result<Self, Self::Error> {
        let embedding = match row.embedding {
            EmbeddingVector::Floats(numbers) => numbers
                .iter()
                .map(Number::as_f64)
                .collect::<Option<_>>()
                .ok_or(VectorError::Number)?,
            EmbeddingVector::Base64(encoded) => {
                let bytes = STANDARD.decode(encoded)?;
                let (words, []) = bytes.as_chunks::<4>() else {
                    return Err(VectorError::Incomplete);
                };
                words
                    .iter()
                    .map(|word| f64::from(f32::from_le_bytes(*word)))
                    .collect()
            }
        };
        Ok(Self { embedding })
    }
}

pub(super) fn normalize_reply(provider: &str, reply: Json) -> Result<Reply, CallError> {
    match provider {
        "ollama" => {
            let wire: NestedVectors = serde_json::from_value(serde_json::to_value(reply)?)?;
            let data = wire
                .embeddings
                .into_iter()
                .map(|embedding| Vector { embedding })
                .collect();
            Ok(Reply { data })
        }
        _ => Ok(serde_json::from_value(serde_json::to_value(reply)?)?),
    }
}

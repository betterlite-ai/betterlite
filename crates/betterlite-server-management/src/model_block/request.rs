use serde::Deserialize;

// BlockModelRequest: the body both routes take, and pydantic ignores extra keys, so serde keeps the default.
#[derive(Debug, Clone, Deserialize)]
pub struct BlockModelRequest {
    pub model_id: String,
}

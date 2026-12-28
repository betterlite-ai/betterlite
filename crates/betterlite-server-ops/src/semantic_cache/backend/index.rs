use betterlite_prompts::redis_semantic_cache::error::RedisSemanticError;
use betterlite_prompts::valkey_semantic_cache::error::ValkeySemanticError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum IndexError {
    #[error(transparent)]
    Redis(#[from] RedisSemanticError),
    #[error(transparent)]
    Valkey(#[from] ValkeySemanticError),
}

use betterlite_tokenizer::count::error::CountError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BuildError {
    #[error(
        "compression_interception cannot score with the embedding_model '{model}': betterlite has no SDK embedding call, so leave it unset to rank with BM25 alone"
    )]
    EmbeddingModel { model: String },
    #[error("the compression_interception token counter cannot be built")]
    Counter(#[source] Box<CountError>),
}

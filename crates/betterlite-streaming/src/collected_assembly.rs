pub mod counter;
pub mod silent;

#[cfg(test)]
mod tests;

use betterlite_redact::error::RedactionError;
use futures_util::FutureExt as _;
use thiserror::Error;

use crate::streamed_response_assembly::records::Chunk;
use crate::streamed_response_assembly::response::Response;
use crate::streamed_response_assembly::{AssemblyError, Request, stream_chunk_builder};

use self::counter::CollectedCounter;
use self::silent::{NoCosts, silent_hooks};

#[derive(Debug, Error)]
pub enum CollectedAssemblyError {
    #[error("the log redactor could not be built: {source}")]
    Redaction {
        #[from]
        source: RedactionError,
    },
    #[error("the collected chunks could not be assembled: {source}")]
    Assembly {
        #[from]
        source: AssemblyError,
    },
    #[error("the collected assembly did not finish in one poll")]
    Pending,
}

// LiteLLM runs stream_chunk_builder synchronously over chunks it already collected, and the bundled counter's futures are ready at once.
pub fn assemble_collected(
    chunks: &[Chunk],
    counter: &CollectedCounter,
    now: i64,
) -> Result<Option<Response>, CollectedAssemblyError> {
    let costs = NoCosts;
    let request = Request {
        chunks: Some(chunks),
        messages: None,
        count_prompt_tokens: None,
        logging: None,
        costs: &costs,
        counter,
        metadata: None,
        now,
    };
    let hooks = silent_hooks()?;
    stream_chunk_builder(&request, &hooks)
        .now_or_never()
        .ok_or(CollectedAssemblyError::Pending)??
}

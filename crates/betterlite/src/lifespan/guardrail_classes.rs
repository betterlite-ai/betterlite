use std::sync::Arc;

use betterlite_server_guardrails::guardrail_dispatch::ports::{
    StreamParts, StreamPartsError, load_stream_parts,
};
use uuid::Uuid;

// Startup builds the shared services once; a missing tokenizer or redactor stops startup with the error returned.
pub fn stream_parts() -> Result<Arc<StreamParts>, StreamPartsError> {
    let built = load_stream_parts(Uuid::new_v4);
    if let Err(error) = &built {
        tracing::error!(%error, "guardrail stream services could not be built");
    }
    built
}

use std::sync::{Arc, Mutex, PoisonError};

use crate::sse_data_generator::types::{CollectedStream, StreamSnapshot};

// CustomStreamWrapper's chunks, messages and model, which the cleanup reads after the item stream is gone
#[derive(Clone, Default)]
pub(crate) struct ChunkLog {
    pub(crate) stream: Arc<Mutex<CollectedStream>>,
}

impl StreamSnapshot for ChunkLog {
    fn collected(&self) -> CollectedStream {
        self.stream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

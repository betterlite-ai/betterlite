use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::LoggingState;
use crate::logging_metadata::exception::ExceptionFacts;
use crate::passthrough_stream_lifecycle::ports::{StreamLoggingJob, StreamWork};

mod tests;

// CustomStreamWrapper's _deferred_stream_complete_args: the assembled response and its cache hit
pub struct ParkedAssembled {
    pub response: Json,
    pub cache_hit: Option<bool>,
}

// The two argument shapes LiteLLM's deferred closures accept
pub enum ParkedArgs {
    Assembled(ParkedAssembled),
    Job(StreamLoggingJob),
}

// LiteLLM's _on_deferred_stream_complete, which post-call guardrails arm before the stream starts
pub trait StreamCompletion: Send + Sync {
    fn complete(&self, args: ParkedArgs) -> StreamWork;
}

// The stream supplies the state when firing so the hook cannot keep its own logging object alive.
#[async_trait]
pub trait DetachedFailureHook: Send + Sync {
    async fn fire(&self, state: Arc<Mutex<LoggingState>>, failure: &ExceptionFacts);
}

// A parked Job's future is Send but not Sync, so it waits in the request's own slot and never here
#[derive(Default)]
pub struct ParkedStream {
    pub detached_drains: Option<Arc<AtomicUsize>>,
    pub on_detached_failure: Option<Arc<dyn DetachedFailureHook>>,
    pub on_complete: Option<Arc<dyn StreamCompletion>>,
    pub assembled: Option<ParkedAssembled>,
}

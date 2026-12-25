use std::sync::{Arc, Weak};

use betterlite_models::decisions::Json;

use crate::passthrough_stream_lifecycle::ports::{
    DeferredStreamLogging, StreamLoggingJob, StreamWork,
};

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

// A parked Job's future is Send but not Sync, so it waits in the request's own slot and never here
#[derive(Default)]
pub struct ParkedStream {
    pub on_complete: Option<Arc<dyn StreamCompletion>>,
    pub assembled: Option<ParkedAssembled>,
    // a weak handle to that slot, set by the arming; a native iterator parks its Job there as LiteLLM sets _deferred_stream_complete_args
    pub job_slot: Option<Weak<dyn DeferredStreamLogging>>,
}

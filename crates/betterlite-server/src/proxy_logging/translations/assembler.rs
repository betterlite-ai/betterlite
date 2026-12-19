use std::sync::Arc;
use std::time::SystemTime;

use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_logging::verbose_hooks::VerboseHooks;
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::collected_assembly::silent::{NoCosts, SilentConsole, SilentLogger};

use super::stamps::epoch_seconds;
use crate::guardrails::chat_guardrail_translation::rewrites::error::RewriteError;
use crate::guardrails::chat_guardrail_translation::rewrites::rebuild_ended_stream::{
    ChunkAssembler, StreamChunkAssembler,
};
use crate::guardrails::chat_guardrail_translation::rewrites::response::ChatResponse;

// No logging object reaches LiteLLM's collected builder either, so usage comes from the chunks and the bundled counter
#[derive(Clone)]
pub struct CollectedAssembler {
    pub counter: Arc<CollectedCounter>,
    pub hooks: Arc<VerboseHooks<SilentLogger, SilentConsole>>,
    pub now: fn() -> SystemTime,
}

impl ChunkAssembler for CollectedAssembler {
    async fn assemble(&self, chunks: &[Object]) -> Result<ChatResponse, RewriteError> {
        let builder = StreamChunkAssembler {
            costs: &NoCosts,
            counter: self.counter.as_ref(),
            hooks: self.hooks.as_ref(),
            now: epoch_seconds((self.now)()),
        };
        builder.assemble(chunks).await
    }
}

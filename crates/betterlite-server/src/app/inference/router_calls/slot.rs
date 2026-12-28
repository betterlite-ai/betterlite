use std::sync::Arc;

use crate::routes::chat::streaming::ChatCalls;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

// the process's one ChatCalls: the chat routes, the v3 limiter's tokenizer and the router's chat target share it
pub(crate) fn chat_calls(state: &ServerState) -> Result<Arc<ChatCalls>, ChatCallsError> {
    let slot = &state.shared.chat_calls.0;
    if let Some(kept) = slot.get() {
        return Ok(Arc::clone(kept));
    }
    let built = Arc::new(ChatCalls::new(
        &state.config,
        Arc::clone(&state.executor),
        state,
    )?);
    Ok(Arc::clone(slot.get_or_init(|| built)))
}

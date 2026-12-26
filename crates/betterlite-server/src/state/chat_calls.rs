use std::sync::{self, Arc};

use crate::routes::chat::streaming::ChatCalls;
use crate::server::error::ChatCallsError;

#[derive(Default)]
pub struct Slot {
    #[expect(
        clippy::disallowed_types,
        reason = "one cell per ServerState that its first reader fills, a field and not global state"
    )]
    pub(crate) cell: sync::OnceLock<Result<Arc<ChatCalls>, Arc<ChatCallsError>>>,
}

use betterlite_logging::passthrough_stream_logging::types::HandlerOutcome;

use crate::pass_through_logging::vertex_passthrough_handler::{
    VertexPassthroughError, VertexPassthroughInput,
};

// B3642's handler holds a cost handle whose trait carries no Send bound, so the runtime keeps the
// handler and the adapter reaches the leaf through this port instead of storing it here.
pub trait VertexPassthroughLeaf: Send + Sync {
    fn vertex_passthrough_handler(
        &self,
        input: VertexPassthroughInput<'_>,
    ) -> Result<HandlerOutcome, VertexPassthroughError>;
}

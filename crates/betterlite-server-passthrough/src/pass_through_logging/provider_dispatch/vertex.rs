use betterlite_logging::passthrough_stream_logging::types::HandlerOutcome;

use crate::pass_through_logging::vertex_passthrough_handler::{
    VertexPassthroughError, VertexPassthroughInput,
};

pub trait VertexPassthroughLeaf: Send + Sync {
    fn vertex_passthrough_handler(
        &self,
        input: VertexPassthroughInput<'_>,
    ) -> Result<HandlerOutcome, VertexPassthroughError>;
}

use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::utf8_text::decode_replacing_invalid;

use crate::vertex_batch_create::payload::decode_vertex_batch_payload;
use crate::vertex_batch_records::types::VertexBatchJobPage;

use super::error::VertexBatchLifecycleError;

mod tests;

// the list call checks for exactly 200 before it reads the page, and the page body takes the create path's bound
pub fn decode_vertex_batch_page(
    reply: &UpstreamResponse,
) -> Result<VertexBatchJobPage, VertexBatchLifecycleError> {
    if reply.status != 200 {
        return Err(VertexBatchLifecycleError::ListStatus {
            status: reply.status,
            message: decode_replacing_invalid(&reply.body),
        });
    }
    let page: VertexBatchJobPage = decode_vertex_batch_payload(&reply.body)?;
    Ok(page)
}

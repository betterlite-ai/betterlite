use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use super::super::fields::text_value;
use super::super::stream_buffer::{drain, forward};
use super::{errors::object_failure, masking::merge_response};
use crate::guardrail_dispatch::scan_vendors::convert;
use crate::guardrail_dispatch::stream::VendorStream;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::{GuardrailBase, failure::GuardrailFailure};
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use betterlite_guardrails::panw_prisma_airs::audit::GuardrailAudit;
use betterlite_guardrails::panw_prisma_airs::construct::PanwPrismaAirs;
use betterlite_guardrails::panw_prisma_airs::hooks::context::HookContext;
use betterlite_guardrails::panw_prisma_airs::hooks::streaming::hook::streaming_iterator_hook;
use betterlite_guardrails::panw_prisma_airs::hooks::streaming::{
    StreamAssembler, StreamAssemblyError, StreamChunk, StreamingResponse,
};
use betterlite_guardrails::prisma_airs_masking::Response as MaskingResponse;
use betterlite_guardrails::tool_permission_responses::reconstruct::reconstruct_chunk;
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::ChatResponse;
use betterlite_streaming::streamed_response_assembly::response::Response as StreamedResponse;
use uuid::Uuid;
pub(super) async fn stream<'call>(
    guard: &'call PanwPrismaAirs,
    base: &'call GuardrailBase,
    clock: &dyn InvocationClock,
    mut stream: VendorStream<'call>,
) -> Result<Option<VendorStream<'call>>, GuardrailFailure> {
    let suppressed = BTreeSet::new();
    let context = HookContext {
        selection: base,
        suppressed: &suppressed,
        new_id: Uuid::new_v4,
    };
    let elapsed = clock.now().duration_since(UNIX_EPOCH).map_err(|source| {
        GuardrailFailure::Other(format!("the stream clock is before the epoch: {source}"))
    })?;
    let created = i64::try_from(elapsed.as_secs()).map_err(|overflow| {
        GuardrailFailure::Other(format!("the stream clock is out of range: {overflow}"))
    })?;
    let assembler = PanwAssembler {
        counter: CollectedCounter::bundled(),
        created,
        assembled: Mutex::new(None),
    };
    let mut audit = GuardrailAudit::default();
    let items = drain(&mut stream.input).await;
    let chunks: Vec<StreamChunk> = items.into_iter().map(to_chunk).collect();
    let response = StreamingResponse {
        chunks,
        assembler: &assembler,
    };
    let future = streaming_iterator_hook(guard, &mut *stream.data, response, &mut audit, &context);
    let forwarded = future
        .await
        .map_err(|error| object_failure(error.status, &*error.detail))?;
    forward(&stream.output, forwarded).await;
    Ok(None)
}
fn to_chunk(item: StreamItem) -> StreamChunk {
    match item {
        StreamItem::Bytes(bytes) => StreamChunk::Bytes(bytes),
        StreamItem::Json(value) => {
            if matches!(
                &value,
                GuardrailValue::Object(fields)
                    if fields.get("object").and_then(text_value) == Some("chat.completion.chunk")
            ) {
                StreamChunk::Model(value)
            } else {
                StreamChunk::Event(value)
            }
        }
    }
}
struct PanwAssembler {
    counter: Option<CollectedCounter>,
    created: i64,
    assembled: Mutex<Option<GuardrailValue>>,
}
impl StreamAssembler for PanwAssembler {
    fn assemble(
        &self,
        chunks: &[GuardrailValue],
    ) -> Result<Option<MaskingResponse>, StreamAssemblyError> {
        let lock = self.assembled.lock();
        let mut slot = lock.unwrap_or_else(PoisonError::into_inner);
        *slot = None;
        let records = chunks
            .iter()
            .map(|chunk| convert::<GuardrailValue, Chunk>(chunk))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_error| StreamAssemblyError)?;
        let counter = self.counter.as_ref().ok_or(StreamAssemblyError)?;
        let assembled = assemble_collected(&records, counter, self.created)
            .map_err(|_error| StreamAssemblyError)?;
        let Some(StreamedResponse::Chat(chat)) = assembled else {
            return Ok(None);
        };
        let value = convert::<ChatResponse, GuardrailValue>(chat.as_ref())
            .map_err(|_error| StreamAssemblyError)?;
        let parsed = convert::<GuardrailValue, MaskingResponse>(&value)
            .map_err(|_error| StreamAssemblyError)?;
        *slot = Some(value);
        Ok(Some(parsed))
    }
    fn reassemble(
        &self,
        response: &MaskingResponse,
    ) -> Result<Vec<StreamChunk>, StreamAssemblyError> {
        let lock = self.assembled.lock();
        let mut slot = lock.unwrap_or_else(PoisonError::into_inner);
        let Some(assembled) = slot.as_mut() else {
            return Err(StreamAssemblyError);
        };
        merge_response(assembled, response).map_err(|_error| StreamAssemblyError)?;
        let GuardrailValue::Object(fields) = assembled else {
            return Err(StreamAssemblyError);
        };
        let chunk = StreamChunk::Model(GuardrailValue::Object(reconstruct_chunk(fields)));
        Ok(vec![chunk])
    }
}

use super::super::common::{
    BTreeSet, GuardrailBase, GuardrailFailure, GuardrailValue, StreamItem, VendorStream,
    convert_json, drain, forward, text_value,
};
use super::errors::object_failure;
use super::hook_context;
use super::masking::merge_response;
use betterlite_guardrails::panw_prisma_airs::audit::GuardrailAudit;
use betterlite_guardrails::panw_prisma_airs::construct::PanwPrismaAirs;
use betterlite_guardrails::panw_prisma_airs::hooks::streaming::hook::streaming_iterator_hook;
use betterlite_guardrails::panw_prisma_airs::hooks::streaming::{
    StreamAssembler, StreamAssemblyError, StreamChunk, StreamingResponse,
};
use betterlite_guardrails::prisma_airs_masking::Response as MaskingResponse;
use betterlite_guardrails::tool_permission_responses::reconstruct::reconstruct_chunk;
use betterlite_streaming::collected_assembly::{assemble_collected, counter::CollectedCounter};
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::Response as StreamedResponse;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
pub(super) async fn stream<'call>(
    guard: &'call PanwPrismaAirs,
    base: &'call GuardrailBase,
    mut stream: VendorStream<'call>,
) -> Result<Option<VendorStream<'call>>, GuardrailFailure> {
    let suppressed = BTreeSet::new();
    let context = hook_context(base, &suppressed);
    let assembler = PanwAssembler {
        counter: CollectedCounter::bundled(),
        created: current_seconds(),
        assembled: Mutex::new(None),
    };
    let mut audit = GuardrailAudit::default();
    let chunks = drain(&mut stream.input)
        .await
        .into_iter()
        .map(to_chunk)
        .collect();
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
            let model = matches!(
                &value,
                GuardrailValue::Object(fields)
                    if fields.get("object").and_then(text_value) == Some("chat.completion.chunk")
            );
            if model {
                StreamChunk::Model(value)
            } else {
                StreamChunk::Event(value)
            }
        }
    }
}
fn current_seconds() -> i64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
    elapsed.map_or(0_i64, |delta| {
        delta.as_secs().try_into().unwrap_or(i64::MAX)
    })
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
        let mut slot = self
            .assembled
            .lock()
            .map_err(|_error| StreamAssemblyError)?;
        *slot = None;
        let records = chunks
            .iter()
            .map(|chunk| convert_json::<Chunk, _>(chunk).map_err(|_error| StreamAssemblyError))
            .collect::<Result<Vec<_>, _>>()?;
        let counter = self.counter.as_ref().ok_or(StreamAssemblyError)?;
        let assembled = assemble_collected(&records, counter, self.created)
            .map_err(|_error| StreamAssemblyError)?;
        let Some(StreamedResponse::Chat(chat)) = assembled else {
            return Ok(None);
        };
        let value: GuardrailValue = convert_json(&*chat).map_err(|_error| StreamAssemblyError)?;
        let parsed =
            convert_json::<MaskingResponse, _>(&value).map_err(|_error| StreamAssemblyError)?;
        *self
            .assembled
            .lock()
            .map_err(|_error| StreamAssemblyError)? = Some(value);
        Ok(Some(parsed))
    }
    fn reassemble(
        &self,
        response: &MaskingResponse,
    ) -> Result<Vec<StreamChunk>, StreamAssemblyError> {
        let mut slot = self
            .assembled
            .lock()
            .map_err(|_error| StreamAssemblyError)?;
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

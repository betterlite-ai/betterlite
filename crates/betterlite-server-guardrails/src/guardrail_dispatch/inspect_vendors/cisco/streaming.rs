use super::super::common::{
    BTreeSet, GuardrailBase, GuardrailEventHooks, GuardrailFailure, GuardrailValue, StreamItem,
    VendorStream, convert_json, drain, forward, has_bytes, text_value,
};
use betterlite_guardrails::cisco_conversation::Fields;
use betterlite_guardrails::cisco_inspection::construct::CiscoInspectionGuardrail;
use betterlite_guardrails::cisco_inspection::hooks::PostCallArgs;
use betterlite_guardrails::cisco_stream_scan::{self, StreamItem as ScanItem};
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
pub(super) async fn stream<'call>(
    guard: &'call CiscoInspectionGuardrail,
    base: &'call GuardrailBase,
    mut stream: VendorStream<'call>,
) -> Result<Option<VendorStream<'call>>, GuardrailFailure> {
    let key = stream.key;
    let user_id = key.get("user_id").and_then(text_value);
    let data = &*stream.data;
    let empty = BTreeSet::new();
    let should_run = base.should_run_guardrail(data, GuardrailEventHooks::PostCall, &empty)?;
    let items = drain(&mut stream.input).await;
    if has_bytes(&items) {
        forward(&stream.output, items).await;
        return Ok(None);
    }
    let mut chunks = Vec::with_capacity(items.len());
    let mut originals = Vec::with_capacity(items.len());
    for item in &items {
        if let StreamItem::Json(value) = item {
            let chunk = convert_json::<Chunk, _>(value)?;
            chunks.push(chunk.clone());
            originals.push((chunk, value.clone()));
        }
    }
    let mut fields = convert_json::<Fields, _>(&*stream.data)?;
    let source = futures_util::stream::iter(chunks.into_iter().map(Ok::<_, GuardrailFailure>));
    let post = PostCallArgs {
        should_run,
        key_user_id: user_id,
    };
    let scanned = cisco_stream_scan::scan_stream(guard, &mut fields, source, post).await?;
    *stream.data = convert_json(&fields)?;
    forward(&stream.output, restore(scanned, &originals)?).await;
    Ok(None)
}
fn restore(
    scanned: Vec<ScanItem>,
    originals: &[(Chunk, GuardrailValue)],
) -> Result<Vec<StreamItem>, GuardrailFailure> {
    let mut next = 0_usize;
    let mut forwarded = Vec::with_capacity(scanned.len());
    for item in scanned {
        match item {
            ScanItem::Sse(text) => forwarded.push(StreamItem::Bytes(text.into_bytes())),
            ScanItem::Chunk(chunk) => {
                let value = if let Some((parsed, original)) = originals.get(next)
                    && parsed == &*chunk
                {
                    next = next.saturating_add(1);
                    original.clone()
                } else {
                    convert_json(&chunk)?
                };
                forwarded.push(StreamItem::Json(value));
            }
        }
    }
    Ok(forwarded)
}

use betterlite_config::sections::cisco_verdict_contracts::InspectionType;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue as Value;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::cisco_conversation::Fields;
use betterlite_guardrails::cisco_inspection::construct::CiscoInspectionGuardrail;
use betterlite_guardrails::cisco_inspection::hooks::PostCallArgs;
use betterlite_guardrails::cisco_stream_scan::{self, StreamItem as ScanItem};
use betterlite_guardrails::guardrail_base::{GuardrailBase, failure::GuardrailFailure};
use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use std::collections::BTreeSet;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use super::super::{
    fields::text_value,
    stream_buffer::{forward, relay},
};
use crate::guardrail_dispatch::{scan_vendors::convert, stream::VendorStream};
pub(super) async fn stream<'call>(
    guard: &'call CiscoInspectionGuardrail,
    base: &'call GuardrailBase,
    inspection_type: InspectionType,
    mut stream: VendorStream<'call>,
) -> Result<Option<VendorStream<'call>>, GuardrailFailure> {
    let set = BTreeSet::new();
    let run = base.should_run_guardrail(&*stream.data, GuardrailEventHooks::PostCall, &set)?;
    if !run || inspection_type != InspectionType::Chat {
        relay(&mut stream.input, &stream.output).await;
        return Ok(None);
    }
    let originals = Arc::new(Mutex::new(Vec::new()));
    let stored = Arc::clone(&originals);
    let mut input = stream.input;
    let source = async_stream::stream! {
        while let Some(item) = input.recv().await {
            match item {
                StreamItem::Json(value) => match convert::<Value, Chunk>(&value) {
                    Ok(chunk) => {
                        stored.lock().unwrap_or_else(PoisonError::into_inner).push(value);
                        yield Ok(chunk);
                    }
                    Err(error) => yield Err(error),
                },
                StreamItem::Bytes(_) => {
                    let text = serde_json::from_str::<Chunk>(r#"{"choices":[{"text":null}]}"#);
                    yield text.map_err(|error| GuardrailFailure::Other(error.to_string()));
                }
            }
        }
    };
    let mut fields = convert::<Object, Fields>(&*stream.data)?;
    let post = PostCallArgs {
        should_run: run,
        key_user_id: stream.key.get("user_id").and_then(text_value),
    };
    let scanned = cisco_stream_scan::scan_stream(guard, &mut fields, source, post).await?;
    *stream.data = convert::<Fields, Object>(&fields)?;
    let saved = mem::take(&mut *originals.lock().unwrap_or_else(PoisonError::into_inner));
    forward(&stream.output, restore(scanned, saved)?).await;
    Ok(None)
}
fn restore(scanned: Vec<ScanItem>, saved: Vec<Value>) -> Result<Vec<StreamItem>, GuardrailFailure> {
    let mut next = 0_usize;
    let mut forwarded = Vec::with_capacity(scanned.len());
    for item in scanned {
        match item {
            ScanItem::Sse(text) => forwarded.push(StreamItem::Bytes(text.into_bytes())),
            ScanItem::Chunk(chunk) => {
                let value = match saved.get(next) {
                    Some(original)
                        if convert::<Value, Chunk>(original).ok().as_ref() == Some(&*chunk) =>
                    {
                        next = next.saturating_add(1);
                        original.clone()
                    }
                    Some(_) | None => convert::<Chunk, Value>(&chunk)?,
                };
                forwarded.push(StreamItem::Json(value));
            }
        }
    }
    Ok(forwarded)
}

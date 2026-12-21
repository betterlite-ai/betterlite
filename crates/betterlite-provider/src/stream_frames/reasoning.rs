use betterlite_streaming::collected_assembly::counter::CollectedCounter;
use betterlite_streaming::stream_chunk_shaping::records::{
    JsonValue, StreamChunk, TokenDetails, Usage,
};
use serde_json::Number;

// stream_chunk_builder fills the reasoning count into the final usage from every reasoning delta it saw.
pub(super) fn with_reasoning_details(
    chunk: &StreamChunk,
    chunks: &[StreamChunk],
) -> Option<StreamChunk> {
    let mut usage = chunk.usage.clone()?;
    let tokens = reasoning_tokens(chunks)?;
    apply_reasoning_tokens(&mut usage, tokens);
    let mut counted = chunk.clone();
    counted.usage = Some(usage);
    Some(counted)
}

fn reasoning_tokens(chunks: &[StreamChunk]) -> Option<i64> {
    let combined = combined_reasoning_content(chunks);
    if combined.is_empty() {
        return None;
    }
    let counter = CollectedCounter::bundled()?;
    let tokens = counter.engine.encode(&combined).ok()?;
    i64::try_from(tokens.len()).ok()
}

fn combined_reasoning_content(chunks: &[StreamChunk]) -> String {
    let mut combined = String::new();
    for chunk in chunks {
        let selected = chunk
            .choices
            .first()
            .is_some_and(|choice| choice.delta.reasoning_content.is_some());
        if !selected {
            continue;
        }
        let texts = chunk
            .choices
            .iter()
            .filter_map(|choice| choice.delta.reasoning_content.as_deref());
        for text in texts {
            combined.push_str(text);
        }
    }
    combined
}

// calculate_usage caps the reasoning count at the completion count and fills only missing details fields.
fn apply_reasoning_tokens(usage: &mut Usage, reasoning: i64) {
    let capped = reasoning.min(usage.completion_tokens);
    let text = usage.completion_tokens.saturating_sub(capped);
    let details = usage.completion_tokens_details.get_or_insert_default();
    fill_missing_counts(details, capped, text);
}

fn fill_missing_counts(details: &mut TokenDetails, reasoning: i64, text: i64) {
    let missing_reasoning = matches!(
        details.extra.get("reasoning_tokens"),
        None | Some(JsonValue::Null)
    );
    if !missing_reasoning {
        return;
    }
    insert_count(details, "reasoning_tokens", reasoning);
    if matches!(
        details.extra.get("text_tokens"),
        None | Some(JsonValue::Null)
    ) {
        insert_count(details, "text_tokens", text);
    }
}

fn insert_count(details: &mut TokenDetails, field: &str, count: i64) {
    details
        .extra
        .insert(field.to_owned(), JsonValue::Number(Number::from(count)));
}

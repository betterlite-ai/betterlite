use std::collections::BTreeMap;

use betterlite_openai::chat::response::ChatUsage;
use betterlite_openai::stream::chunk::Chunk;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum UsageError {
    #[error("usage counter overflow for {field}")]
    Overflow { field: String },
}

// stream_chunk_builder(chunks).usage over the usage the failed stream reported, without the tokenizer estimate.
#[must_use]
pub fn partial_usage(chunks: &[Chunk]) -> Option<ChatUsage> {
    let mut prompt_tokens: Option<u64> = None;
    let mut completion_tokens: Option<u64> = None;
    let mut prompt_details: Option<BTreeMap<String, Option<u64>>> = None;
    let mut completion_details: Option<BTreeMap<String, Option<u64>>> = None;
    for usage in chunks.iter().filter_map(|chunk| chunk.usage.as_ref()) {
        prompt_tokens = keep_reported(prompt_tokens, usage.prompt_tokens);
        completion_tokens = keep_reported(completion_tokens, usage.completion_tokens);
        prompt_details = usage.prompt_tokens_details.clone().or(prompt_details);
        completion_details = usage
            .completion_tokens_details
            .clone()
            .or(completion_details);
    }
    let prompt_total = prompt_tokens?;
    let completion_total = completion_tokens?;
    Some(ChatUsage {
        passthrough: BTreeMap::new(),
        prompt_tokens: prompt_total,
        completion_tokens: completion_total,
        total_tokens: prompt_total.checked_add(completion_total)?,
        prompt_tokens_details: prompt_details,
        completion_tokens_details: completion_details,
    })
}

// A reported count is never replaced by a later zero, and a first zero is still the count that was reported.
fn keep_reported(current: Option<u64>, reported: u64) -> Option<u64> {
    if current.is_some_and(|existing| existing > 0) {
        return current;
    }
    Some(reported)
}

// BaseTokenUsageProcessor.combine_usage_objects over the fallback usage and the failed stream's partial usage.
pub fn combine(fallback: &ChatUsage, partial: &ChatUsage) -> Result<ChatUsage, UsageError> {
    Ok(ChatUsage {
        passthrough: BTreeMap::new(),
        prompt_tokens: sum(
            fallback.prompt_tokens,
            partial.prompt_tokens,
            "prompt_tokens",
        )?,
        completion_tokens: sum(
            fallback.completion_tokens,
            partial.completion_tokens,
            "completion_tokens",
        )?,
        total_tokens: sum(fallback.total_tokens, partial.total_tokens, "total_tokens")?,
        prompt_tokens_details: combine_details(
            fallback.prompt_tokens_details.as_ref(),
            partial.prompt_tokens_details.as_ref(),
        )?,
        completion_tokens_details: combine_details(
            fallback.completion_tokens_details.as_ref(),
            partial.completion_tokens_details.as_ref(),
        )?,
    })
}

fn sum(fallback: u64, partial: u64, field: &str) -> Result<u64, UsageError> {
    fallback
        .checked_add(partial)
        .ok_or_else(|| UsageError::Overflow {
            field: field.to_owned(),
        })
}

// Every key the newer details carry is summed, a missing count counting as zero; the fallback's own keys stay.
fn combine_details(
    fallback: Option<&BTreeMap<String, Option<u64>>>,
    partial: Option<&BTreeMap<String, Option<u64>>>,
) -> Result<Option<BTreeMap<String, Option<u64>>>, UsageError> {
    let Some(partial_counts) = partial else {
        return Ok(fallback.cloned());
    };
    let mut combined = fallback.cloned().unwrap_or_default();
    for (field, reported) in partial_counts {
        let current = combined.get(field).copied().flatten().unwrap_or(0_u64);
        let total = sum(current, reported.unwrap_or(0_u64), field)?;
        combined.insert(field.clone(), Some(total));
    }
    Ok(Some(combined))
}

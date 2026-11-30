use betterlite_logging::fields::usage::Usage;
use betterlite_models::decisions::Json;
use betterlite_vertex::grounding_requests::GroundingRequests;
use indexmap::IndexMap;
use serde_json::Number;

use super::VertexAiLiveError;
use super::metadata::{self, Totals};
use super::turns;

pub(crate) fn session_usage(messages: &[Json]) -> Result<Option<Usage>, VertexAiLiveError> {
    let Some(totals) = metadata::aggregate(messages)? else {
        return Ok(None);
    };
    let grounding = turns::session_grounding_requests(messages)?;
    Ok(Some(record(&totals, grounding)?))
}

pub(crate) fn record(
    totals: &Totals,
    grounding: GroundingRequests,
) -> Result<Usage, VertexAiLiveError> {
    let prompt_tokens = declared_or_sum(totals.prompt_tokens, &totals.prompt_modalities)?;
    let completion_tokens =
        declared_or_sum(totals.candidates_tokens, &totals.candidate_modalities)?;
    let total_tokens = if totals.total_tokens == 0 {
        prompt_tokens
            .checked_add(completion_tokens)
            .ok_or(VertexAiLiveError::TotalsOverflow)?
    } else {
        totals.total_tokens
    };
    Ok(Usage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
        prompt_tokens_details: Some(prompt_details(totals, grounding)),
        completion_tokens_details: Some(modality_details(&totals.candidate_modalities)),
        server_tool_use: None,
        cost: None,
        extras: IndexMap::new(),
    })
}

fn declared_or_sum(
    declared: i64,
    modalities: &IndexMap<String, i64>,
) -> Result<i64, VertexAiLiveError> {
    if declared == 0 {
        sum_modalities(modalities)
    } else {
        Ok(declared)
    }
}

fn prompt_details(totals: &Totals, grounding: GroundingRequests) -> IndexMap<String, Json> {
    let mut details = modality_details(&totals.prompt_modalities);
    if totals.tool_use_tokens != 0 {
        details.insert(
            "tool_use_tokens".to_owned(),
            Json::Number(Number::from(totals.tool_use_tokens)),
        );
    }
    insert_count(
        &mut details,
        "web_search_requests",
        grounding.web_search_requests,
    );
    insert_count(
        &mut details,
        "google_maps_grounding_requests",
        grounding.google_maps_grounding_requests,
    );
    details
}

fn sum_modalities(totals: &IndexMap<String, i64>) -> Result<i64, VertexAiLiveError> {
    let mut sum = 0_i64;
    for count in totals.values() {
        sum = sum
            .checked_add(*count)
            .ok_or(VertexAiLiveError::TotalsOverflow)?;
    }
    Ok(sum)
}

fn modality_details(totals: &IndexMap<String, i64>) -> IndexMap<String, Json> {
    let mut details = IndexMap::new();
    for (modality, name) in [
        ("TEXT", "text_tokens"),
        ("AUDIO", "audio_tokens"),
        ("IMAGE", "image_tokens"),
        ("VIDEO", "video_tokens"),
    ] {
        if let Some(count) = totals.get(modality) {
            details.insert(name.to_owned(), Json::Number(Number::from(*count)));
        }
    }
    details
}

fn insert_count(details: &mut IndexMap<String, Json>, name: &str, count: Option<i64>) {
    if let Some(found) = count {
        details.insert(name.to_owned(), Json::Number(Number::from(found)));
    }
}

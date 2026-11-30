use betterlite_models::decisions::Json;
use betterlite_vertex::grounding_requests::{GroundingRequests, calculate_grounding_requests};

use super::VertexAiLiveError;
use super::metadata;

// A turn ends at its usageMetadata frame, so grounding after the last one belongs to no turn.
pub(crate) fn turns(messages: &[Json]) -> Vec<&[Json]> {
    let mut found = Vec::new();
    let mut start = 0;
    for (index, message) in messages.iter().enumerate() {
        if metadata::object_field(message, "usageMetadata").is_some()
            && let Some(turn) = messages.get(start..=index)
        {
            found.push(turn);
            start = index.saturating_add(1);
        }
    }
    found
}

pub(crate) fn session_grounding_requests(
    messages: &[Json],
) -> Result<GroundingRequests, VertexAiLiveError> {
    let mut web_requests = 0_i64;
    let mut maps_requests = 0_i64;
    for turn in turns(messages) {
        let requests = calculate_grounding_requests(&grounding_metadata(turn));
        web_requests = web_requests
            .checked_add(requests.web_search_requests.unwrap_or(0))
            .ok_or(VertexAiLiveError::CountOverflow {
                field: "web_search_requests",
            })?;
        maps_requests = maps_requests
            .checked_add(requests.google_maps_grounding_requests.unwrap_or(0))
            .ok_or(VertexAiLiveError::CountOverflow {
                field: "google_maps_grounding_requests",
            })?;
    }
    Ok(GroundingRequests {
        web_search_requests: (web_requests != 0).then_some(web_requests),
        google_maps_grounding_requests: (maps_requests != 0).then_some(maps_requests),
    })
}

fn grounding_metadata(turn: &[Json]) -> Vec<Json> {
    let mut found = Vec::new();
    for message in turn {
        let Some(content) = metadata::object_field(message, "serverContent") else {
            continue;
        };
        if let Some(Json::Object(fields)) = content.get("groundingMetadata") {
            found.push(Json::Object(fields.clone()));
        }
    }
    found
}

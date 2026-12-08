use betterlite_core::cost::batch_status::{BatchCostStatus, RequestCounts};
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::response_tool_calls::projections::ToolCallResponse;
use betterlite_prompts::tool_spend::response_tool_call_names;

use super::interaction;

#[derive(Clone)]
pub enum CallbackResponse {
    Absent,
    Mapping(JsonObject),
    Batch(BatchFields),
    Interaction(Box<InteractionsApiResponse>),
    Other,
}

impl CallbackResponse {
    // Batch retrieves and interaction polls branch on the concrete class, so they never leave the process
    #[must_use]
    pub const fn is_offloadable(&self) -> bool {
        match self {
            Self::Absent | Self::Mapping(_) => true,
            Self::Batch(_) | Self::Interaction(_) | Self::Other => false,
        }
    }

    #[must_use]
    pub const fn body(&self) -> Option<&JsonObject> {
        match self {
            Self::Mapping(body) => Some(body),
            Self::Absent | Self::Batch(_) | Self::Interaction(_) | Self::Other => None,
        }
    }

    // response_tool_call_names over the raw response, whichever surface carried the tool calls
    #[must_use]
    pub fn tool_call_names(&self) -> Vec<String> {
        let Some(body) = self.body() else {
            return Vec::new();
        };
        let Ok(text) = serde_json::to_string(body) else {
            return Vec::new();
        };
        let Ok(response) = serde_json::from_str::<ToolCallResponse>(&text) else {
            return Vec::new();
        };
        response_tool_call_names(&response)
    }

    #[must_use]
    pub fn batch_status(&self) -> Option<BatchCostStatus<'_>> {
        let Self::Batch(fields) = self else {
            return None;
        };
        Some(BatchCostStatus {
            status: fields.status.as_deref().unwrap_or(""),
            output_file_id: fields.output_file_id.as_deref(),
            request_counts: fields.request_counts,
        })
    }
}

#[derive(Clone)]
pub struct BatchFields {
    pub status: Option<String>,
    pub output_file_id: Option<String>,
    pub request_counts: Option<RequestCounts>,
}

#[must_use]
pub fn classify(call_type: &str, response: Option<&Json>) -> CallbackResponse {
    if interaction::BATCH_CALL_TYPES.contains(&call_type) {
        return response.map_or(CallbackResponse::Absent, |value| {
            CallbackResponse::Batch(batch_fields(value))
        });
    }
    if interaction::INTERACTION_CALL_TYPES.contains(&call_type)
        && let Some(value) = response
        && let Ok(text) = serde_json::to_string(value)
        && let Ok(parsed) = serde_json::from_str::<InteractionsApiResponse>(&text)
    {
        return CallbackResponse::Interaction(Box::new(parsed));
    }
    match response {
        Some(Json::Object(body)) => CallbackResponse::Mapping(body.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            CallbackResponse::Other
        }
        Some(Json::Null) | None => CallbackResponse::Absent,
    }
}

fn batch_fields(response: &Json) -> BatchFields {
    let Json::Object(fields) = response else {
        return BatchFields {
            status: None,
            output_file_id: None,
            request_counts: None,
        };
    };
    BatchFields {
        status: text(fields.get("status")),
        output_file_id: text(fields.get("output_file_id")),
        request_counts: request_counts(fields.get("request_counts")),
    }
}

fn request_counts(value: Option<&Json>) -> Option<RequestCounts> {
    let Some(Json::Object(fields)) = value else {
        return None;
    };
    Some(RequestCounts {
        total: counter(fields.get("total"))?,
        completed: counter(fields.get("completed"))?,
    })
}

fn counter(value: Option<&Json>) -> Option<i64> {
    match value {
        Some(Json::Number(number)) => number.as_i64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn text(value: Option<&Json>) -> Option<String> {
    match value {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

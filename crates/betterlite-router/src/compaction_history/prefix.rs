use std::sync::Arc;

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_input_messages::{InputRequest, input_messages};
use betterlite_core::api::responses_tool_namespaces::responses_tools::responses_tools_to_chat;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, Tool};

use super::blocks::field_text;
use super::compactor::ResponsesPrefix;
use super::error::{CompactionError, CompactionSource, ErrorKind};

pub struct CachedPrefix {
    pub cache: Arc<DualLocalCache>,
    pub limits: ApiLimits,
}

fn conversion_error(source: CompactionSource) -> CompactionError {
    CompactionError {
        kind: ErrorKind::Conversion,
        model: String::new(),
        reason: source.to_string(),
        source: Some(source),
    }
}

impl ResponsesPrefix for CachedPrefix {
    fn messages(
        &self,
        items: &[Json],
        request: &Json,
    ) -> Result<Vec<ChatMessage>, CompactionError> {
        let instructions = match request {
            Json::Object(fields) => field_text(fields, "instructions").map(str::to_owned),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        };
        let input_request = InputRequest {
            input: Some(Json::List(items.to_vec())),
            instructions,
        };
        let messages = input_messages(&input_request, false, self.limits, &self.cache)
            .map_err(|source| conversion_error(CompactionSource::Input(source)))?;
        messages
            .into_iter()
            .map(serde_json::from_value::<ChatMessage>)
            .collect::<Result<Vec<ChatMessage>, serde_json::Error>>()
            .map_err(|source| conversion_error(CompactionSource::Json(source)))
    }

    fn tools(&self, tools: &[Json]) -> Result<Vec<Tool>, CompactionError> {
        let conversion = responses_tools_to_chat(tools)
            .map_err(|source| conversion_error(CompactionSource::Tools(source)))?;
        for warning in &conversion.warnings {
            tracing::warn!("{warning}");
        }
        conversion
            .chat_tools
            .into_iter()
            .map(|chat_tool| {
                serde_json::to_value(chat_tool)
                    .and_then(serde_json::from_value::<Tool>)
                    .map_err(|source| conversion_error(CompactionSource::Json(source)))
            })
            .collect()
    }
}

mod tests;

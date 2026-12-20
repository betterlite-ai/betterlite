use std::sync::Arc;

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::{ApiBoundariesInput, ApiLimits, ItemsBoundary};
use betterlite_core::api::responses_input_messages::error::InputMessagesError;
use betterlite_core::api::responses_input_messages::{InputRequest, input_messages};
use betterlite_core::api::responses_tool_namespaces::responses_tools::responses_tools_to_chat;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, Tool};

use self::validation::validate_input_items;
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

fn tool_count(tools: &[Json]) -> usize {
    let mut count = tools.len();
    for tool in tools {
        let Json::Object(fields) = tool else {
            continue;
        };
        let namespace = matches!(fields.get("type"), Some(Json::Text(kind)) if kind == "namespace");
        if namespace && let Some(Json::List(members)) = fields.get("tools") {
            count = count.saturating_add(tool_count(members));
        }
    }
    count
}

impl ResponsesPrefix for CachedPrefix {
    fn messages(
        &self,
        items: &[Json],
        request: &Json,
    ) -> Result<Vec<ChatMessage>, CompactionError> {
        self.limits
            .check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: items.len(),
            }))
            .map_err(|source| {
                conversion_error(CompactionSource::Input(InputMessagesError::Limit(source)))
            })?;
        validate_input_items(items)
            .map_err(|source| conversion_error(CompactionSource::Validation(source)))?;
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
            .map(|message| {
                let explicit_null_content = message
                    .get("content")
                    .filter(|value| value.is_null())
                    .cloned();
                let mut converted = serde_json::from_value::<ChatMessage>(message)?;
                if let Some(content) = explicit_null_content {
                    converted.passthrough.insert("content".to_owned(), content);
                }
                Ok(converted)
            })
            .collect::<Result<Vec<ChatMessage>, serde_json::Error>>()
            .map_err(|source| conversion_error(CompactionSource::Json(source)))
    }

    fn tools(&self, tools: &[Json]) -> Result<Vec<Tool>, CompactionError> {
        self.limits
            .check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: tool_count(tools),
            }))
            .map_err(|source| conversion_error(CompactionSource::Limit(source)))?;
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
pub mod validation;

use std::sync::Arc;

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::{
    ApiBoundariesInput, ApiLimitError, ApiLimits, ItemsBoundary,
};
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

const MAP_FIELDS: [&str; 9] = [
    "annotations",
    "arguments",
    "attributes",
    "env",
    "headers",
    "input_examples",
    "input_schema",
    "output_schema",
    "parameters",
];

fn check_nested_limits(value: &Json, limits: ApiLimits, in_map: bool) -> Result<(), ApiLimitError> {
    match value {
        Json::List(items) => {
            limits.check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: items.len(),
            }))?;
            for item in items {
                check_nested_limits(item, limits, in_map)?;
            }
            Ok(())
        }
        Json::Object(fields) => {
            if in_map {
                limits.check(ApiBoundariesInput::Items(ItemsBoundary {
                    known_count: fields.len(),
                }))?;
            }
            for (name, item) in fields {
                let mapped = in_map || MAP_FIELDS.contains(&name.as_str());
                check_nested_limits(item, limits, mapped)?;
            }
            Ok(())
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => Ok(()),
    }
}

fn check_content_limits(content: &Json, limits: ApiLimits) -> Result<(), ApiLimitError> {
    let Json::List(blocks) = content else {
        return check_nested_limits(content, limits, false);
    };
    limits.check(ApiBoundariesInput::Items(ItemsBoundary {
        known_count: blocks.len(),
    }))?;
    for block in blocks {
        let Json::Object(fields) = block else {
            check_nested_limits(block, limits, false)?;
            continue;
        };
        for (name, value) in fields {
            let mapped = name != "annotations" && MAP_FIELDS.contains(&name.as_str());
            check_nested_limits(value, limits, mapped)?;
        }
    }
    Ok(())
}

fn check_items_limits(items: &[Json], limits: ApiLimits) -> Result<(), ApiLimitError> {
    limits.check(ApiBoundariesInput::Items(ItemsBoundary {
        known_count: items.len(),
    }))?;
    for item in items {
        let Json::Object(fields) = item else {
            check_nested_limits(item, limits, false)?;
            continue;
        };
        for (name, value) in fields {
            if name == "content" {
                check_content_limits(value, limits)?;
            } else {
                check_nested_limits(value, limits, MAP_FIELDS.contains(&name.as_str()))?;
            }
        }
    }
    Ok(())
}

impl ResponsesPrefix for CachedPrefix {
    fn messages(
        &self,
        items: &[Json],
        request: &Json,
    ) -> Result<Vec<ChatMessage>, CompactionError> {
        check_items_limits(items, self.limits).map_err(|source| {
            conversion_error(CompactionSource::Input(InputMessagesError::Limit(source)))
        })?;
        let validated = validate_input_items(items)
            .map_err(|source| conversion_error(CompactionSource::Validation(source)))?;
        let instructions = match request {
            Json::Object(fields) => field_text(fields, "instructions").map(str::to_owned),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        };
        let input_request = InputRequest {
            input: Some(Json::List(validated)),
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
        for tool in tools {
            check_nested_limits(tool, self.limits, false)
                .map_err(|source| conversion_error(CompactionSource::Limit(source)))?;
        }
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

use betterlite_models::decisions::Json;
use serde::de::DeserializeOwned;

use self::schema::{InputItem, ItemRef, MessageItem};
use crate::compaction_history::error::RequestValidationError;

pub mod schema;

type Verdict = Result<(), RequestValidationError>;

fn invalid_error(position: usize, kind: &str, source: serde_json::Error) -> RequestValidationError {
    RequestValidationError::Invalid {
        position,
        kind: kind.to_owned(),
        source,
    }
}

fn parse<T>(position: usize, kind: &str, item: &Json) -> Verdict
where
    T: DeserializeOwned,
{
    let parsed = serde_json::to_value(item).and_then(serde_json::from_value::<T>);
    match parsed {
        Ok(_) => Ok(()),
        Err(source) => Err(invalid_error(position, kind, source)),
    }
}

fn validate_untyped(position: usize, item: &Json) -> Verdict {
    let message = parse::<MessageItem>(position, "message", item);
    if message.is_ok() {
        return Ok(());
    }
    let reference = parse::<ItemRef>(position, "item_reference", item);
    if reference.is_ok() {
        return Ok(());
    }
    message
}

fn validate_known(position: usize, kind: &str, item: &Json) -> Verdict {
    let parsed = serde_json::to_value(item).and_then(serde_json::from_value::<InputItem>);
    let known = parsed.map_err(|source| invalid_error(position, kind, source))?;
    match known {
        InputItem::Message(_)
        | InputItem::FunctionCall(_)
        | InputItem::CustomToolCall(_)
        | InputItem::FunctionCallOutput(_)
        | InputItem::CustomToolCallOutput(_)
        | InputItem::ComputerCall(_)
        | InputItem::ComputerCallOutput(_)
        | InputItem::FileSearchCall(_)
        | InputItem::WebSearchCall(_)
        | InputItem::ToolSearchCall(_)
        | InputItem::ToolSearchOutput(_)
        | InputItem::AdditionalTools(_)
        | InputItem::Reasoning(_)
        | InputItem::Compaction(_)
        | InputItem::ImageGenerationCall(_)
        | InputItem::CodeInterpreterCall(_)
        | InputItem::LocalShellCall(_)
        | InputItem::LocalShellCallOutput(_)
        | InputItem::ShellCall(_)
        | InputItem::ShellCallOutput(_)
        | InputItem::ApplyPatchCall(_)
        | InputItem::ApplyPatchCallOutput(_)
        | InputItem::McpListTools(_)
        | InputItem::McpApprovalRequest(_)
        | InputItem::McpApprovalResponse(_)
        | InputItem::McpCall(_)
        | InputItem::CompactionTrigger(_)
        | InputItem::ItemReference(_)
        | InputItem::Program(_)
        | InputItem::ProgramOutput(_) => Ok(()),
        InputItem::Unknown => Err(RequestValidationError::UnknownType {
            position,
            kind: kind.to_owned(),
        }),
    }
}

fn validate_item(position: usize, item: &Json) -> Verdict {
    let Json::Object(fields) = item else {
        return Ok(());
    };
    match fields.get("type") {
        None => validate_untyped(position, item),
        Some(Json::Null) => parse::<ItemRef>(position, "item_reference", item),
        Some(Json::Text(kind)) => validate_known(position, kind.as_str(), item),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(RequestValidationError::TypeNotText { position })
        }
    }
}

pub(crate) fn validate_input_items(items: &[Json]) -> Verdict {
    for (position, item) in items.iter().enumerate() {
        validate_item(position, item)?;
    }
    Ok(())
}

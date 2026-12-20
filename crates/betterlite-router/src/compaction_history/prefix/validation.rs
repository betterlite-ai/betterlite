use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::de::DeserializeOwned;

use self::schema::{EasyMsg, InputItem, ItemRef};
use crate::compaction_history::error::RequestValidationError;

pub mod schema;

type Verdict<T> = Result<T, RequestValidationError>;

fn invalid_error(position: usize, kind: &str, source: serde_json::Error) -> RequestValidationError {
    RequestValidationError::Invalid {
        position,
        kind: kind.to_owned(),
        source,
    }
}

fn parse<T>(position: usize, kind: &str, item: &Json) -> Verdict<T>
where
    T: DeserializeOwned,
{
    serde_json::to_value(item)
        .and_then(serde_json::from_value::<T>)
        .map_err(|source| invalid_error(position, kind, source))
}

fn reference_item(reference: ItemRef) -> Json {
    let mut fields = IndexMap::new();
    fields.insert("id".to_owned(), Json::Text(reference.id));
    Json::Object(fields)
}

fn validate_untyped(position: usize, item: &Json) -> Verdict<Option<ItemRef>> {
    let message = parse::<EasyMsg>(position, "message", item);
    if message.is_ok() {
        return Ok(None);
    }
    if let Ok(reference) = parse::<ItemRef>(position, "item_reference", item) {
        return Ok(Some(reference));
    }
    message.map(|_| None)
}

fn validate_known(position: usize, kind: &str, item: &Json) -> Verdict<Option<ItemRef>> {
    let known = parse::<InputItem>(position, kind, item)?;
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
        | InputItem::Program(_)
        | InputItem::ProgramOutput(_) => Ok(None),
        InputItem::ItemReference(reference) => Ok(Some(*reference)),
        InputItem::Unknown => Err(RequestValidationError::UnknownType {
            position,
            kind: kind.to_owned(),
        }),
    }
}

fn validate_item(position: usize, item: &Json) -> Verdict<Json> {
    let Json::Object(fields) = item else {
        return Ok(item.clone());
    };
    let reference = match fields.get("type") {
        None => validate_untyped(position, item)?.map(reference_item),
        Some(Json::Null) => Some(reference_item(parse::<ItemRef>(
            position,
            "item_reference",
            item,
        )?)),
        Some(Json::Text(kind)) => {
            validate_known(position, kind.as_str(), item)?.map(reference_item)
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(RequestValidationError::TypeNotText { position });
        }
    };
    Ok(reference.unwrap_or_else(|| item.clone()))
}

pub(crate) fn validate_input_items(items: &[Json]) -> Verdict<Vec<Json>> {
    items
        .iter()
        .enumerate()
        .map(|(position, item)| validate_item(position, item))
        .collect()
}

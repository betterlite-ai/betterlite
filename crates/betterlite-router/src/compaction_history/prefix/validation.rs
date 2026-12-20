use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Serialize;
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

fn add_refusal_text(value: &mut Json) {
    let Json::Object(fields) = value else {
        return;
    };
    let Some(Json::List(blocks)) = fields.get_mut("content") else {
        return;
    };
    for block in blocks {
        let Json::Object(block_fields) = block else {
            continue;
        };
        if !matches!(block_fields.get("type"), Some(Json::Text(kind)) if kind == "refusal") {
            continue;
        }
        if let Some(Json::Text(refusal)) = block_fields.get("refusal") {
            let text = refusal.clone();
            block_fields.insert("text".to_owned(), Json::Text(text));
        }
    }
}

fn encode<T>(position: usize, kind: &str, value: &T) -> Verdict<Json>
where
    T: Serialize,
{
    let mut encoded = serde_json::to_value(value)
        .and_then(serde_json::from_value::<Json>)
        .map_err(|source| invalid_error(position, kind, source))?;
    add_refusal_text(&mut encoded);
    Ok(encoded)
}

fn validate_untyped(position: usize, item: &Json) -> Verdict<Json> {
    match parse::<EasyMsg>(position, "message", item) {
        Ok(message) => encode(position, "message", &message),
        Err(error) => match parse::<ItemRef>(position, "item_reference", item) {
            Ok(reference) => Ok(reference_item(reference)),
            Err(_) => Err(error),
        },
    }
}

fn validate_item(position: usize, item: &Json) -> Verdict<Json> {
    let Json::Object(fields) = item else {
        return Ok(item.clone());
    };
    match fields.get("type") {
        None => validate_untyped(position, item),
        Some(Json::Null) => Ok(reference_item(parse::<ItemRef>(
            position,
            "item_reference",
            item,
        )?)),
        Some(Json::Text(kind)) if kind.as_str() == "item_reference" => {
            Ok(reference_item(parse::<ItemRef>(
                position,
                kind.as_str(),
                item,
            )?))
        }
        Some(Json::Text(kind)) => {
            let known = parse::<InputItem>(position, kind.as_str(), item)?;
            if matches!(&known, InputItem::Unknown) {
                return Err(RequestValidationError::UnknownType {
                    position,
                    kind: kind.to_owned(),
                });
            }
            encode(position, kind.as_str(), &known)
        }
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(RequestValidationError::TypeNotText { position })
        }
    }
}

pub(crate) fn validate_input_items(items: &[Json]) -> Verdict<Vec<Json>> {
    items
        .iter()
        .enumerate()
        .map(|(position, item)| validate_item(position, item))
        .collect()
}

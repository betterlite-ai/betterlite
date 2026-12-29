use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;

use super::super::convert::{ConvertError, ListValue, ObjectValue, TextValue, field};

pub(super) fn generated_ids(
    fields: &JsonObject,
    count: usize,
) -> Result<Vec<Option<String>>, ConvertError> {
    let Some(items) = field::<ListValue>(fields, "generated_ids")? else {
        return Ok(Vec::new());
    };
    if items.len() != count {
        return Err(ConvertError::Field {
            field: "generated_ids",
            expected: "one value per model_list entry",
        });
    }
    items
        .into_iter()
        .map(|item| match item {
            Json::Null => Ok(None),
            Json::Text(id) => Ok(Some(id)),
            Json::Number(_) | Json::Bool(_) | Json::Object(_) | Json::List(_) => {
                Err(ConvertError::Field {
                    field: "generated_ids",
                    expected: "a list of strings or nulls",
                })
            }
        })
        .collect()
}

pub(super) fn model_entries(fields: &JsonObject) -> Result<Vec<ModelEntry>, ConvertError> {
    let Some(items) = field::<ListValue>(fields, "model_list")? else {
        return Ok(Vec::new());
    };
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        entries.push(entry_of(item)?);
    }
    Ok(entries)
}

fn entry_of(item: Json) -> Result<ModelEntry, ConvertError> {
    let Json::Object(entry) = item else {
        return Err(ConvertError::Field {
            field: "model_list",
            expected: "a list of objects",
        });
    };
    let model_name = field::<TextValue>(&entry, "model_name")?.ok_or(ConvertError::Field {
        field: "model_name",
        expected: "a string",
    })?;
    let params = field::<ObjectValue>(&entry, "litellm_params")?.ok_or(ConvertError::Field {
        field: "litellm_params",
        expected: "a JSON object",
    })?;
    let model_info = field::<ObjectValue>(&entry, "model_info")?.unwrap_or_default();
    let extra: JsonObject = entry
        .iter()
        .filter(|(key, _value)| {
            !matches!(key.as_str(), "model_name" | "litellm_params" | "model_info")
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Ok(ModelEntry {
        model_name,
        litellm_params: params,
        model_info,
        extra,
    })
}

pub(crate) fn sanitized_entry(entry: &ModelEntry) -> Json {
    let mut params = JsonObject::new();
    if let Some(model) = entry.litellm_params.get("model")
        && !matches!(model, Json::Null)
    {
        params.insert(String::from("model"), model.clone());
    }
    let mut row = JsonObject::new();
    row.insert(
        String::from("model_name"),
        Json::Text(entry.model_name.clone()),
    );
    row.insert(String::from("litellm_params"), Json::Object(params));
    Json::Object(row)
}

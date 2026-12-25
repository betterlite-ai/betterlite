use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;

use super::super::convert::{ConvertError, list_field, object_field, text_field};

pub(super) fn model_entries(fields: &JsonObject) -> Result<Vec<ModelEntry>, ConvertError> {
    let Some(items) = list_field(fields, "model_list")? else {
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
    let model_name = text_field(&entry, "model_name")?.ok_or_else(|| ConvertError::Field {
        field: "model_name",
        expected: "a string",
    })?;
    let params = object_field(&entry, "litellm_params")?.ok_or_else(|| ConvertError::Field {
        field: "litellm_params",
        expected: "a JSON object",
    })?;
    let model_info = object_field(&entry, "model_info")?.unwrap_or_default();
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

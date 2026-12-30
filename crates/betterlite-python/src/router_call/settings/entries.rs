use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::static_eligibility::environment::active_in_environment;
use betterlite_router_ports::proxy_router::parts::RouterParts;

use super::super::convert::{ConvertError, ListValue, ObjectValue, TextValue, field};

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

pub(super) fn resolve(parts: &mut RouterParts, fields: &JsonObject) -> Result<(), ConvertError> {
    let current = parts.construction.environment.as_deref();
    let mut keys = field::<ListValue>(fields, "generated_ids")?.map(Vec::into_iter);
    let invalid = ConvertError::Field {
        field: "generated_ids",
        expected: "one string or null per native model_list entry",
    };
    // SDK requests have no environment. Only consume selectors already matched on the native copy.
    for entry in &mut parts.entries {
        if matches!(active_in_environment(&entry.model_info, current), Ok(true)) {
            entry.model_info.shift_remove("supported_environments");
        }
        let Some(pending) = &mut keys else { continue };
        let orgs = entry.litellm_params.get("organization");
        let slots = match (entry.model_info.get("id"), orgs) {
            (Some(Json::Null), Some(Json::List(names))) => names.len().max(1),
            _ => 1,
        };
        for _slot in 0..slots {
            parts.generated_ids.push(match pending.next() {
                Some(Json::Null) => None,
                Some(Json::Text(id)) => Some(id),
                _ => return Err(invalid),
            });
        }
    }
    match keys.and_then(|mut rest| rest.next()) {
        None => Ok(()),
        Some(_) => Err(invalid),
    }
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

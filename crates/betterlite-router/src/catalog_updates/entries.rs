use std::collections::BTreeSet;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::Deserialize;

use crate::deployment_identity::construct::DeploymentInput;
use crate::deployment_identity::stable_id::generate_model_id;

// One model_list entry as the YAML or the database hands it over.
#[derive(Clone, Debug, Deserialize)]
pub struct ModelEntry {
    pub model_name: String,
    pub litellm_params: JsonObject,
    #[serde(default)]
    pub model_info: JsonObject,
    #[serde(flatten)]
    pub extra: JsonObject,
}

fn id_text(model_info: &JsonObject) -> Option<String> {
    match model_info.get("id") {
        Some(Json::Text(id)) => Some(id.clone()),
        Some(Json::Number(id)) => Some(id.to_string()),
        _ => None,
    }
}

// The ids the list itself declares more than once; an id a builder generated is never declared.
fn declared_twice(entries: &[ModelEntry]) -> BTreeSet<String> {
    let declared: Vec<String> = entries
        .iter()
        .filter_map(|entry| id_text(&entry.model_info))
        .collect();
    declared
        .iter()
        .filter(|id| declared.iter().filter(|other| other == id).count() > 1)
        .cloned()
        .collect()
}

// The first half of set_model_list: declared and duplicate ids, generated ids and one input per organization.
#[must_use]
pub fn deployment_inputs(
    entries: &[ModelEntry],
    generated_ids: &[Option<String>],
) -> Vec<DeploymentInput> {
    let duplicate_ids = declared_twice(entries);
    let mut inputs = Vec::new();
    let mut ids = generated_ids.iter();
    for entry in entries {
        let mut model_info = entry.model_info.clone();
        let declared_id = id_text(&model_info);
        // The SDK supplies extra UUIDs for null IDs. Gateway IDs always align with source rows.
        let many = generated_ids.len() > entries.len() && model_info.get("id") == Some(&Json::Null);
        // the builder hashed the row's params before it converted their numbers, as LiteLLM does
        let filled = match (ids.next().cloned().flatten(), model_info.get("id")) {
            (Some(id), None | Some(Json::Null)) => Some(id),
            (_, None) => Some(generate_model_id(&entry.model_name, &entry.litellm_params)),
            _ => None,
        };
        if let Some(id) = filled {
            model_info.insert("id".to_owned(), Json::Text(id));
        }
        let input = DeploymentInput {
            model_name: entry.model_name.clone(),
            litellm_params: entry.litellm_params.clone(),
            model_info,
            extra: entry.extra.clone(),
            declared_id,
            duplicate_ids: duplicate_ids.clone(),
        };
        let Some(Json::List(organizations)) = entry.litellm_params.get("organization") else {
            inputs.push(input);
            continue;
        };
        for (index, organization) in organizations.iter().enumerate() {
            let mut per_organization = input.clone();
            if many && index != 0 {
                let id = ids.next().cloned().flatten().map_or(Json::Null, Json::Text);
                per_organization.model_info.insert("id".to_owned(), id);
            }
            per_organization
                .litellm_params
                .insert("organization".to_owned(), organization.clone());
            inputs.push(per_organization);
        }
    }
    inputs
}

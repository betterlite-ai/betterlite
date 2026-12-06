use std::collections::BTreeSet;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

// _deployment_matches_allowed_model_names: the internal routing key first, then the public team name.
#[must_use]
pub fn deployment_matches_allowed_model_names(
    model: &JsonObject,
    allowed: &BTreeSet<String>,
) -> bool {
    if let Some(Json::Text(name)) = model.get("model_name")
        && allowed.contains(name)
    {
        return true;
    }
    let Some(Json::Object(info)) = model.get("model_info") else {
        return false;
    };
    match info.get("team_public_model_name") {
        Some(Json::Text(public)) => allowed.contains(public),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            false
        }
    }
}

// _filter_v1_model_info_deployments: no allowlist leaves every row as it is.
#[must_use]
pub fn filter_v1_model_info_deployments(
    models: Vec<JsonObject>,
    allowed: Option<&BTreeSet<String>>,
) -> Vec<JsonObject> {
    let Some(names) = allowed else {
        return models;
    };
    models
        .into_iter()
        .filter(|model| deployment_matches_allowed_model_names(model, names))
        .collect()
}

// _translate_model_name_for_response: a team-scoped internal routing key is presented by its public name; the row is copied, never changed.
#[must_use]
pub fn translate_model_name_for_response(model: &JsonObject) -> JsonObject {
    let Some(Json::Object(info)) = model.get("model_info") else {
        return model.clone();
    };
    let (Some(Json::Text(team_public)), Some(Json::Text(team_id))) =
        (info.get("team_public_model_name"), info.get("team_id"))
    else {
        return model.clone();
    };
    if team_public.is_empty() || team_id.is_empty() {
        return model.clone();
    }
    let current = match model.get("model_name") {
        Some(Json::Text(name)) => name.as_str(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            ""
        }
    };
    let prefix = format!("model_name_{team_id}_");
    if !current.starts_with(&prefix) {
        return model.clone();
    }
    let mut translated = model.clone();
    translated.insert("model_name".to_owned(), Json::Text(team_public.clone()));
    translated
}

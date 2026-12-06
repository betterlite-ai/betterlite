use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, WildcardError};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;

pub(crate) fn model_name(row: &JsonObject) -> Option<&str> {
    match row.get("model_name") {
        Some(Json::Text(name)) => Some(name.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn model_info(row: &JsonObject) -> Option<&JsonObject> {
    match row.get("model_info") {
        Some(Json::Object(info)) => Some(info),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_)) => {
            None
        }
    }
}

fn info_text<'info>(info: &'info JsonObject, field: &str) -> Option<&'info str> {
    match info.get(field) {
        Some(Json::Text(value)) if !value.is_empty() => Some(value.as_str()),
        None
        | Some(
            Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::List(_)
            | Json::Object(_)
            | Json::Text(_),
        ) => None,
    }
}

// Router.get_model_names: alias rows count and a team-scoped row yields nothing without a team id.
#[must_use]
pub(crate) fn proxy_model_names(rows: &[JsonObject]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for row in rows {
        if model_info(row)
            .and_then(|info| info_text(info, "team_id"))
            .is_some()
        {
            continue;
        }
        if let Some(name) = model_name(row)
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

// Router.get_model_access_groups: each model_info.access_groups entry names the models it grants.
#[must_use]
pub(crate) fn model_access_groups(rows: &[JsonObject]) -> IndexMap<String, Vec<String>> {
    let mut groups: IndexMap<String, Vec<String>> = IndexMap::new();
    for row in rows {
        let Some(info) = model_info(row) else {
            continue;
        };
        let Some(Json::List(entries)) = info.get("access_groups") else {
            continue;
        };
        let Some(name) = model_name(row) else {
            continue;
        };
        for entry in entries {
            if let Json::Text(group) = entry {
                groups
                    .entry(group.clone())
                    .or_insert_with(Vec::new)
                    .push(name.to_owned());
            }
        }
    }
    groups
}

// Router.get_model_list as a wildcard's expansion asks it: the rows serving that name, parsed into their params.
pub(super) struct RowLookup<'rows> {
    pub(super) rows: &'rows [JsonObject],
}

fn row_serves(row: &JsonObject, model: &str, team_id: Option<&str>) -> bool {
    let info = model_info(row);
    let owner = info.and_then(|fields| info_text(fields, "team_id"));
    if let (Some(caller_team), Some(owner)) = (team_id, owner) {
        return owner == caller_team
            && info.and_then(|fields| info_text(fields, "team_public_model_name")) == Some(model);
    }
    if owner.is_some() {
        return false;
    }
    model_name(row) == Some(model)
}

impl DeploymentLookup for RowLookup<'_> {
    fn model_rows(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<ModelParameters>, WildcardError> {
        let mut rows = Vec::new();
        for row in self.rows {
            if !row_serves(row, model, team_id) {
                continue;
            }
            let Some(Json::Object(params)) = row.get("litellm_params") else {
                continue;
            };
            rows.push(ModelParameters::parse(params)?);
        }
        Ok(rows)
    }
}

pub(super) fn undiscoverable(row: &JsonObject) -> bool {
    model_info(row).is_some_and(|info| matches!(info.get("discoverable"), Some(Json::Bool(false))))
}

pub(super) fn listed_model_names(rows: &[JsonObject]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for row in rows {
        if let Some(name) = model_name(row)
            && !names.iter().any(|known| known == name)
        {
            names.push(name.to_owned());
        }
    }
    names
}

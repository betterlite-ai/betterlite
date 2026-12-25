use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, WildcardError};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;

// The routing key and the metadata object of one deployment row, read together because every selection step asks for both.
pub struct RowFields<'row> {
    pub name: Option<&'row str>,
    pub info: Option<&'row JsonObject>,
}

#[must_use]
pub fn row_fields(row: &JsonObject) -> RowFields<'_> {
    let name = match row.get("model_name") {
        Some(Json::Text(name)) => Some(name.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    };
    let info = match row.get("model_info") {
        Some(Json::Object(info)) => Some(info),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Text(_)) => {
            None
        }
    };
    RowFields { name, info }
}

#[must_use]
pub fn info_text<'info>(info: &'info JsonObject, field: &str) -> Option<&'info str> {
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
        let fields = row_fields(row);
        if fields
            .info
            .and_then(|info| info_text(info, "team_id"))
            .is_some()
        {
            continue;
        }
        if let Some(name) = fields.name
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
        let fields = row_fields(row);
        let Some(info) = fields.info else {
            continue;
        };
        let Some(Json::List(entries)) = info.get("access_groups") else {
            continue;
        };
        let Some(name) = fields.name else {
            continue;
        };
        for entry in entries {
            if let Json::Text(group) = entry {
                groups
                    .entry(group.clone())
                    .or_default()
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
    let fields = row_fields(row);
    let owner = fields.info.and_then(|info| info_text(info, "team_id"));
    if let (Some(caller_team), Some(row_owner)) = (team_id, owner) {
        return row_owner == caller_team
            && fields
                .info
                .and_then(|info| info_text(info, "team_public_model_name"))
                == Some(model);
    }
    if owner.is_some() {
        return false;
    }
    fields.name == Some(model)
}

mod tests;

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

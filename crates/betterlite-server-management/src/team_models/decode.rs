use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use serde::Serialize;

use crate::team_models::request::TeamModelsRequest;

pub fn decode_request(body: &[u8]) -> Result<TeamModelsRequest, Vec<Issue>> {
    if body.is_empty() {
        return Err(vec![Issue {
            kind: "missing",
            loc: vec![LocSegment::Field("body")],
            msg: "Field required",
        }]);
    }
    let parsed: JsonData = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => {
            return Err(vec![Issue {
                kind: "json_invalid",
                loc: vec![LocSegment::Field("body")],
                msg: "JSON decode error",
            }]);
        }
    };
    let JsonData::Object(fields) = parsed else {
        return Err(vec![Issue {
            kind: "model_attributes_type",
            loc: vec![LocSegment::Field("body")],
            msg: "Input should be a valid dictionary or object to extract fields from",
        }]);
    };
    match (team_id_field(&fields), models_field(&fields)) {
        (Ok(team_id), Ok(models)) => Ok(TeamModelsRequest { team_id, models }),
        (team_id, models) => {
            let mut issues = Vec::new();
            if let Err(mut found) = team_id {
                issues.append(&mut found);
            }
            if let Err(mut found) = models {
                issues.append(&mut found);
            }
            Err(issues)
        }
    }
}

fn team_id_field(fields: &BTreeMap<String, JsonData>) -> Result<String, Vec<Issue>> {
    match fields.get("team_id") {
        None => Err(vec![field_issue("missing", "Field required", "team_id")]),
        Some(JsonData::String(team_id)) => Ok(team_id.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => Err(vec![field_issue(
            "string_type",
            "Input should be a valid string",
            "team_id",
        )]),
    }
}

fn models_field(fields: &BTreeMap<String, JsonData>) -> Result<Vec<String>, Vec<Issue>> {
    let Some(value) = fields.get("models") else {
        return Err(vec![field_issue("missing", "Field required", "models")]);
    };
    let JsonData::Array(items) = value else {
        return Err(vec![Issue {
            kind: "list_type",
            loc: vec![LocSegment::Field("body"), LocSegment::Field("models")],
            msg: "Input should be a valid list",
        }]);
    };
    let mut models = Vec::with_capacity(items.len());
    let mut issues = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            JsonData::String(model) => models.push(model.clone()),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => {
                issues.push(Issue {
                    kind: "string_type",
                    loc: vec![
                        LocSegment::Field("body"),
                        LocSegment::Field("models"),
                        LocSegment::Index(index),
                    ],
                    msg: "Input should be a valid string",
                });
            }
        }
    }
    if issues.is_empty() {
        return Ok(models);
    }
    Err(issues)
}

fn field_issue(kind: &'static str, msg: &'static str, field: &'static str) -> Issue {
    Issue {
        kind,
        loc: vec![LocSegment::Field("body"), LocSegment::Field(field)],
        msg,
    }
}

// FastAPI's loc holds a string key or an integer list index
#[derive(Clone, Copy, Serialize)]
#[serde(untagged)]
pub enum LocSegment {
    Field(&'static str),
    Index(usize),
}

// FastAPI's request validation issue: type, loc and msg, with the input field left out
#[derive(Serialize)]
pub struct Issue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: Vec<LocSegment>,
    pub msg: &'static str,
}

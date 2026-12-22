pub mod projection;
mod route;
mod tests;
pub(crate) mod validation;

use crate::routes::{team_member_delete, team_member_writes};
use crate::state::ServerState;
use axum::Router;
use axum::routing::patch;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::cisco_conversation::json::Json;
use betterlite_server_management::scim_member_identity::member_value::json_object_fields;
use betterlite_server_management::scim_projections::truthiness::is_set;
use betterlite_server_management::scim_records::group::{Member, MemberKind};
use std::slice;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub enum MemberPath {
    Groups,
    Members,
}

#[must_use]
pub fn decode_scim_member_path(bytes: &[u8], attribute: MemberPath) -> Vec<String> {
    let Ok(path) = str::from_utf8(bytes) else {
        return Vec::new();
    };
    let Some((name, filter)) = path.split_once('[') else {
        return Vec::new();
    };
    let expected = match attribute {
        MemberPath::Groups => "groups",
        MemberPath::Members => "members",
    };
    let normalized = name.trim_matches(space).replace('\u{17f}', "s");
    if !normalized.eq_ignore_ascii_case(expected) {
        return Vec::new();
    }
    filter_id(filter).into_iter().collect()
}

const fn space(character: char) -> bool {
    match character {
        '\u{1c}'..='\u{1f}' => true,
        _ => character.is_whitespace(),
    }
}

fn filter_id(filter: &str) -> Option<String> {
    let body = filter
        .trim_matches(space)
        .strip_suffix(']')?
        .trim_end_matches(space);
    let (field, comparison) = body.split_once(space)?;
    let (operator, literal) = comparison.trim_start_matches(space).split_once(space)?;
    if !field.eq_ignore_ascii_case("value") || !operator.eq_ignore_ascii_case("eq") {
        return None;
    }
    let quoted = literal.trim_start_matches(space);
    let quote @ ('\'' | '"') = quoted.chars().next()? else {
        return None;
    };
    let mut chars = quoted.strip_prefix(quote)?.strip_suffix(quote)?.chars();
    let mut id = String::new();
    while let Some(character) = chars.next() {
        match character {
            '\\' => id.push(chars.next().filter(|escaped| *escaped != '\n')?),
            other => id.push(other),
        }
    }
    (!id.is_empty()).then_some(id)
}

pub fn parse_member_entries(value: &JsonData) -> Result<Vec<Member>, serde_json::Error> {
    let entries = if let JsonData::Array(items) = value {
        items.as_slice()
    } else {
        slice::from_ref(value)
    };
    let mut members = Vec::new();
    for entry in entries {
        if let JsonData::String(id) = entry {
            members.push(Member {
                value: id.clone(),
                display: None,
                kind: MemberKind::default(),
            });
            continue;
        }
        let Some(fields) = json_object_fields(entry) else {
            continue;
        };
        let Some(id) = fields.get("value").filter(|item| is_set(item)) else {
            continue;
        };
        let display = fields
            .get("display")
            .filter(|item| !matches!(item, JsonData::Null));
        let kind = fields.get("type").and_then(|item| match item {
            JsonData::String(text) => Some(text.clone()),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => None,
        });
        members.push(Member {
            value: attribute_text(id)?,
            display: display.map(attribute_text).transpose()?,
            kind: MemberKind(kind),
        });
    }
    Ok(members)
}

fn attribute_text(value: &JsonData) -> Result<String, serde_json::Error> {
    if let JsonData::String(text) = value {
        return Ok(text.clone());
    }
    let encoded = serde_json::to_string(value)?;
    Ok(Json::parse(&encoded).python_str())
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/scim/v2/Users/{user_id}", patch(route::patch_user))
        .with_state(Arc::new(route::Services {
            server: Arc::clone(state),
            add: team_member_writes::enrollment(state).0,
            remove: team_member_delete::engine::build(state),
        }))
}

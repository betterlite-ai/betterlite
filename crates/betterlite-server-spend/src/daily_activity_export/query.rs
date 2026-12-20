use std::collections::BTreeMap;

use betterlite_db::daily_activity_contracts::ExportType;
use serde::Serialize;

use crate::daily_activity_entities::query::{
    AgentQueryParams, CustomerQueryParams, EntityQueryParams, OrganizationQueryParams,
    TagQueryParams,
};
use crate::daily_activity_scopes::query::{TeamQueryParams, UserQueryParams};
use crate::daily_activity_scopes::resolvers::Entity;

use super::FileFormat;

pub const ENUM_MESSAGE: &str =
    "Input should be 'daily', 'daily_with_keys', 'daily_with_models' or 'daily_with_users'";
pub const FORMAT_MESSAGE: &str = "Input should be 'csv' or 'json'";
pub const INTEGER_MESSAGE: &str =
    "Input should be a valid integer, unable to parse string as an integer";
pub const BOOLEAN_MESSAGE: &str = "Input should be a valid boolean, unable to interpret input";

// The query validation envelope B003 uses: one issue per refused parameter, in the order FastAPI checks them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueryIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: [&'static str; 2],
    pub msg: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRequest {
    pub params: EntityQueryParams,
    pub export_type: ExportType,
    pub file_format: FileFormat,
}

// The route's dependencies in order: the entity query fields, then export_type, then format.
pub fn decode(entity: Entity, raw_query: Option<&str>) -> Result<ExportRequest, Vec<QueryIssue>> {
    let values = values(raw_query);
    let mut issues = Vec::new();
    let params = entity_params(entity, &values, &mut issues);
    let export_type = export_type(&values, &mut issues);
    let file_format = file_format(&values, &mut issues);
    if issues.is_empty() {
        return Ok(ExportRequest {
            params,
            export_type,
            file_format,
        });
    }
    Err(issues)
}

// FastAPI reads the last value of a repeated scalar parameter, so the map keeps that one.
fn values(raw_query: Option<&str>) -> BTreeMap<String, String> {
    form_urlencoded::parse(raw_query.unwrap_or("").as_bytes())
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect()
}

// The five window fields every scoped entity query shares, in declaration order around its id lists.
macro_rules! window_params {
    ($values:expr, $issues:expr; $variant:ident, $params:ident, $include:ident, $exclude:ident) => {
        EntityQueryParams::$variant($params {
            $include: $values.get(stringify!($include)).cloned(),
            start_date: $values.get("start_date").cloned(),
            end_date: $values.get("end_date").cloned(),
            model: $values.get("model").cloned(),
            api_key_hash: $values.get("api_key").cloned(),
            $exclude: $values.get(stringify!($exclude)).cloned(),
            timezone: integer($values, "timezone", $issues),
        })
    };
    ($values:expr, $issues:expr; $variant:ident, $params:ident, $exclude:ident) => {
        EntityQueryParams::$variant($params {
            start_date: $values.get("start_date").cloned(),
            end_date: $values.get("end_date").cloned(),
            model: $values.get("model").cloned(),
            api_key_hash: $values.get("api_key").cloned(),
            $exclude: $values.get(stringify!($exclude)).cloned(),
            timezone: integer($values, "timezone", $issues),
        })
    };
}

fn entity_params(
    entity: Entity,
    values: &BTreeMap<String, String>,
    issues: &mut Vec<QueryIssue>,
) -> EntityQueryParams {
    match entity {
        Entity::User => EntityQueryParams::User(UserQueryParams {
            start_date: values.get("start_date").cloned(),
            end_date: values.get("end_date").cloned(),
            model: values.get("model").cloned(),
            api_key_hash: values.get("api_key").cloned(),
            user_id: values.get("user_id").cloned(),
            timezone: integer(values, "timezone", issues),
            include_current_utc_day: boolean(values, "include_current_utc_day", issues),
        }),
        Entity::Team => {
            window_params!(values, issues; Team, TeamQueryParams, team_ids, exclude_team_ids)
        }
        Entity::Tag => window_params!(values, issues; Tag, TagQueryParams, tags),
        Entity::Organization => {
            window_params!(values, issues; Organization, OrganizationQueryParams, organization_ids, exclude_organization_ids)
        }
        Entity::Customer => {
            window_params!(values, issues; Customer, CustomerQueryParams, end_user_ids, exclude_end_user_ids)
        }
        Entity::Agent => {
            window_params!(values, issues; Agent, AgentQueryParams, agent_ids, exclude_agent_ids)
        }
    }
}

fn export_type(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> ExportType {
    let requested = values.get("export_type").map_or("daily", String::as_str);
    let known = [
        ("daily", ExportType::Daily),
        ("daily_with_keys", ExportType::DailyWithKeys),
        ("daily_with_models", ExportType::DailyWithModels),
        ("daily_with_users", ExportType::DailyWithUsers),
    ];
    let found = known.iter().find(|entry| entry.0 == requested);
    if let Some(entry) = found {
        return entry.1;
    }
    issues.push(QueryIssue {
        kind: "enum",
        loc: ["query", "export_type"],
        msg: ENUM_MESSAGE,
    });
    ExportType::Daily
}

// The query name is `format`; a `file_format` parameter is unknown to FastAPI and ignored.
fn file_format(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> FileFormat {
    let Some(requested) = values.get("format") else {
        return FileFormat::Csv;
    };
    if requested == "json" {
        return FileFormat::Json;
    }
    if requested != "csv" {
        issues.push(QueryIssue {
            kind: "literal_error",
            loc: ["query", "format"],
            msg: FORMAT_MESSAGE,
        });
    }
    FileFormat::Csv
}

fn integer(
    values: &BTreeMap<String, String>,
    name: &'static str,
    issues: &mut Vec<QueryIssue>,
) -> Option<i64> {
    let text = values.get(name)?;
    match text.trim().parse::<i64>() {
        Ok(number) => Some(number),
        Err(_error) => {
            issues.push(QueryIssue {
                kind: "int_parsing",
                loc: ["query", name],
                msg: INTEGER_MESSAGE,
            });
            None
        }
    }
}

// pydantic's accepted boolean words, case-insensitively; anything else is the 422, never a default.
fn boolean(
    values: &BTreeMap<String, String>,
    name: &'static str,
    issues: &mut Vec<QueryIssue>,
) -> bool {
    let Some(raw) = values.get(name) else {
        return false;
    };
    let word = raw.to_ascii_lowercase();
    if word == "true" || word == "false" {
        return word == "true";
    }
    if word == "1" || word == "t" || word == "y" || word == "on" || word == "yes" {
        return true;
    }
    if word == "0" || word == "f" || word == "n" || word == "off" || word == "no" {
        return false;
    }
    issues.push(QueryIssue {
        kind: "bool_parsing",
        loc: ["query", name],
        msg: BOOLEAN_MESSAGE,
    });
    false
}

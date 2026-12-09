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

impl QueryIssue {
    const fn new(kind: &'static str, name: &'static str, msg: &'static str) -> Self {
        Self {
            kind,
            loc: ["query", name],
            msg,
        }
    }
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
        Entity::Team => EntityQueryParams::Team(TeamQueryParams {
            team_ids: values.get("team_ids").cloned(),
            start_date: values.get("start_date").cloned(),
            end_date: values.get("end_date").cloned(),
            model: values.get("model").cloned(),
            api_key_hash: values.get("api_key").cloned(),
            exclude_team_ids: values.get("exclude_team_ids").cloned(),
            timezone: integer(values, "timezone", issues),
        }),
        Entity::Tag => EntityQueryParams::Tag(TagQueryParams {
            start_date: values.get("start_date").cloned(),
            end_date: values.get("end_date").cloned(),
            model: values.get("model").cloned(),
            api_key_hash: values.get("api_key").cloned(),
            tags: values.get("tags").cloned(),
            timezone: integer(values, "timezone", issues),
        }),
        Entity::Organization => EntityQueryParams::Organization(OrganizationQueryParams {
            organization_ids: values.get("organization_ids").cloned(),
            start_date: values.get("start_date").cloned(),
            end_date: values.get("end_date").cloned(),
            model: values.get("model").cloned(),
            api_key_hash: values.get("api_key").cloned(),
            exclude_organization_ids: values.get("exclude_organization_ids").cloned(),
            timezone: integer(values, "timezone", issues),
        }),
        Entity::Customer => EntityQueryParams::Customer(CustomerQueryParams {
            end_user_ids: values.get("end_user_ids").cloned(),
            start_date: values.get("start_date").cloned(),
            end_date: values.get("end_date").cloned(),
            model: values.get("model").cloned(),
            api_key_hash: values.get("api_key").cloned(),
            exclude_end_user_ids: values.get("exclude_end_user_ids").cloned(),
            timezone: integer(values, "timezone", issues),
        }),
        Entity::Agent => EntityQueryParams::Agent(AgentQueryParams {
            agent_ids: values.get("agent_ids").cloned(),
            start_date: values.get("start_date").cloned(),
            end_date: values.get("end_date").cloned(),
            model: values.get("model").cloned(),
            api_key_hash: values.get("api_key").cloned(),
            exclude_agent_ids: values.get("exclude_agent_ids").cloned(),
            timezone: integer(values, "timezone", issues),
        }),
    }
}

fn export_type(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> ExportType {
    match values.get("export_type").map(String::as_str) {
        None | Some("daily") => ExportType::Daily,
        Some("daily_with_keys") => ExportType::DailyWithKeys,
        Some("daily_with_models") => ExportType::DailyWithModels,
        Some("daily_with_users") => ExportType::DailyWithUsers,
        Some(_) => {
            issues.push(QueryIssue::new("enum", "export_type", ENUM_MESSAGE));
            ExportType::Daily
        }
    }
}

// The query name is `format`; a `file_format` parameter is unknown to FastAPI and ignored.
fn file_format(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> FileFormat {
    match values.get("format").map(String::as_str) {
        None | Some("csv") => FileFormat::Csv,
        Some("json") => FileFormat::Json,
        Some(_) => {
            issues.push(QueryIssue::new("literal_error", "format", FORMAT_MESSAGE));
            FileFormat::Csv
        }
    }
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
            issues.push(QueryIssue::new("int_parsing", name, INTEGER_MESSAGE));
            None
        }
    }
}

// pydantic's accepted boolean words; anything else is the 422, never a default.
fn boolean(
    values: &BTreeMap<String, String>,
    name: &'static str,
    issues: &mut Vec<QueryIssue>,
) -> bool {
    let Some(text) = values.get(name) else {
        return false;
    };
    match text.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "t" | "true" | "y" | "yes" => true,
        "0" | "off" | "f" | "false" | "n" | "no" => false,
        _ => {
            issues.push(QueryIssue::new("bool_parsing", name, BOOLEAN_MESSAGE));
            false
        }
    }
}

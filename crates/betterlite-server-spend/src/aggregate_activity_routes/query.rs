use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::email_date::python_int;
use betterlite_db::daily_activity_repository::USAGE_KEY_SEARCH_MAX;
use betterlite_db::daily_activity_sql::USAGE_TOP_API_KEYS_MAX;
use betterlite_server_management::user_activity::query::QueryIssue;
use serde::Serialize;

use crate::daily_activity_entities::query::{
    AgentQueryParams, CustomerQueryParams, EntityQueryParams, OrganizationQueryParams,
    TagQueryParams,
};
use crate::daily_activity_scopes::query::{TeamQueryParams, UserQueryParams};
use crate::daily_activity_scopes::resolvers::Entity;
use crate::usage_ai_chat::constants::USAGE_TOP_API_KEYS_DEFAULT;

const USAGE_KEY_SEARCH_DEFAULT: i64 = 100;
const INT_MESSAGE: &str = "Input should be a valid integer, unable to parse string as an integer";
const BOOL_MESSAGE: &str = "Input should be a valid boolean, unable to interpret input";
// ast-grep-ignore: no-python-habits - pydantic's bool_parsing spells out these literals; betterlite_env::flag drops t, f, y and n and reads an empty value as unset
const FALSE_WORDS: [&str; 6] = ["0", "off", "f", "false", "n", "no"];
// ast-grep-ignore: no-python-habits - the same bool_parsing list for true values
const TRUE_WORDS: [&str; 6] = ["1", "on", "t", "true", "y", "yes"];

// the five window fields every entity query carries, read once and copied into the entity's own params
struct CommonParams {
    start_date: Option<String>,
    end_date: Option<String>,
    model: Option<String>,
    api_key_hash: Option<String>,
    timezone: Option<i64>,
}

fn common_params(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> CommonParams {
    CommonParams {
        start_date: values.get("start_date").cloned(),
        end_date: values.get("end_date").cloned(),
        model: values.get("model").cloned(),
        api_key_hash: values.get("api_key").cloned(),
        timezone: integer(
            issues,
            "timezone",
            values.get("timezone").map(String::as_str),
        ),
    }
}

// the entity's own fields start unset; the route overwrites the ones it reads from the query
macro_rules! common_window {
    ($params:ty { $($field:ident: $value:expr),* $(,)? }) => {
        impl From<CommonParams> for $params {
            fn from(common: CommonParams) -> Self {
                Self {
                    start_date: common.start_date,
                    end_date: common.end_date,
                    model: common.model,
                    api_key_hash: common.api_key_hash,
                    timezone: common.timezone,
                    $($field: $value,)*
                }
            }
        }
    };
}

common_window!(UserQueryParams {
    user_id: None,
    include_current_utc_day: false
});
common_window!(TeamQueryParams {
    team_ids: None,
    exclude_team_ids: None
});
common_window!(TagQueryParams { tags: None });
common_window!(OrganizationQueryParams {
    organization_ids: None,
    exclude_organization_ids: None
});
common_window!(CustomerQueryParams {
    end_user_ids: None,
    exclude_end_user_ids: None
});
common_window!(AgentQueryParams {
    agent_ids: None,
    exclude_agent_ids: None
});

pub(super) fn entity_params(
    entity: Entity,
    values: &BTreeMap<String, String>,
    issues: &mut Vec<QueryIssue>,
) -> EntityQueryParams {
    let common = common_params(values, issues);
    match entity {
        Entity::User => EntityQueryParams::User(UserQueryParams {
            user_id: values.get("user_id").cloned(),
            include_current_utc_day: user_flag(values, issues),
            ..UserQueryParams::from(common)
        }),
        Entity::Team => EntityQueryParams::Team(TeamQueryParams {
            team_ids: values.get("team_ids").cloned(),
            exclude_team_ids: values.get("exclude_team_ids").cloned(),
            ..TeamQueryParams::from(common)
        }),
        Entity::Tag => EntityQueryParams::Tag(TagQueryParams {
            tags: values.get("tags").cloned(),
            ..TagQueryParams::from(common)
        }),
        Entity::Organization => EntityQueryParams::Organization(OrganizationQueryParams {
            organization_ids: values.get("organization_ids").cloned(),
            exclude_organization_ids: values.get("exclude_organization_ids").cloned(),
            ..OrganizationQueryParams::from(common)
        }),
        Entity::Customer => EntityQueryParams::Customer(CustomerQueryParams {
            end_user_ids: values.get("end_user_ids").cloned(),
            exclude_end_user_ids: values.get("exclude_end_user_ids").cloned(),
            ..CustomerQueryParams::from(common)
        }),
        Entity::Agent => EntityQueryParams::Agent(AgentQueryParams {
            agent_ids: values.get("agent_ids").cloned(),
            exclude_agent_ids: values.get("exclude_agent_ids").cloned(),
            ..AgentQueryParams::from(common)
        }),
    }
}

// one integer parameter with its own default and upper bound: api_key_limit on the aggregated route, limit on the search route
pub(super) struct LimitSpec {
    name: &'static str,
    default: i64,
    maximum: i64,
}

const API_KEY_LIMIT: LimitSpec = LimitSpec {
    name: "api_key_limit",
    default: USAGE_TOP_API_KEYS_DEFAULT,
    maximum: USAGE_TOP_API_KEYS_MAX,
};
pub(super) const SEARCH_LIMIT: LimitSpec = LimitSpec {
    name: "limit",
    default: USAGE_KEY_SEARCH_DEFAULT,
    maximum: USAGE_KEY_SEARCH_MAX,
};

// pydantic applies the bound to the parsed value, so 0 and the maximum are checked after parsing
pub(super) fn limit_value(
    issues: &mut Vec<QueryIssue>,
    values: &BTreeMap<String, String>,
    spec: LimitSpec,
) -> i64 {
    let text = values.get(spec.name).map(String::as_str);
    let limit = integer(issues, spec.name, text).unwrap_or(spec.default);
    if limit < 1 {
        issues.push(issue(
            "greater_than_equal",
            spec.name,
            "Input should be greater than or equal to 1",
        ));
    }
    if limit > spec.maximum {
        issues.push(issue(
            "less_than_equal",
            spec.name,
            &format!("Input should be less than or equal to {}", spec.maximum),
        ));
    }
    limit
}

pub(super) fn api_key_limit(
    issues: &mut Vec<QueryIssue>,
    values: &BTreeMap<String, String>,
) -> i64 {
    limit_value(issues, values, API_KEY_LIMIT)
}

pub(super) struct SearchBounds {
    pub(super) search: String,
    pub(super) limit: i64,
}

// the search route's fragment: pydantic reports a missing one before an empty one
pub(super) fn search_text(value: Option<&str>) -> Result<String, QueryIssue> {
    match value {
        None => Err(missing_search()),
        Some(text) if text.is_empty() => Err(short_search()),
        Some(text) => Ok(text.clone()),
    }
}

fn missing_search() -> QueryIssue {
    issue("missing", "search", "Field required")
}

fn short_search() -> QueryIssue {
    issue(
        "string_too_short",
        "search",
        "String should have at least 1 character",
    )
}

fn user_flag(values: &BTreeMap<String, String>, issues: &mut Vec<QueryIssue>) -> bool {
    let Some(text) = values.get("include_current_utc_day") else {
        return false;
    };
    match boolean(text) {
        Some(parsed) => parsed,
        None => {
            issues.push(issue(
                "bool_parsing",
                "include_current_utc_day",
                BOOL_MESSAGE,
            ));
            false
        }
    }
}

fn integer(issues: &mut Vec<QueryIssue>, name: &'static str, value: Option<&str>) -> Option<i64> {
    let text = value?;
    match parse_int_text(text) {
        Some(parsed) => Some(parsed),
        None => {
            issues.push(issue("int_parsing", name, INT_MESSAGE));
            None
        }
    }
}

// pydantic trims the text and takes a zero fraction past the dot; the digits before it follow Python's int()
fn parse_int_text(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let (digits, zero_fraction) = match trimmed.split_once('.') {
        None => (trimmed, true),
        Some((whole, fraction)) => (
            whole,
            !fraction.is_empty() && fraction.bytes().all(|byte| byte == b'0'),
        ),
    };
    if !zero_fraction {
        return None;
    }
    python_int(digits)
}

fn boolean(value: &str) -> Option<bool> {
    let lowered = value.to_ascii_lowercase();
    if FALSE_WORDS.contains(&lowered.as_str()) {
        return Some(false);
    }
    TRUE_WORDS.contains(&lowered.as_str()).then_some(true)
}

fn issue(kind: &'static str, name: &'static str, message: &str) -> QueryIssue {
    QueryIssue {
        kind,
        loc: ["query", name],
        msg: message.to_owned(),
    }
}

pub(super) fn validation(issues: Vec<QueryIssue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody { detail: issues }),
    )
        .into_response()
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<QueryIssue>,
}

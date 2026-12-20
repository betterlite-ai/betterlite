pub mod values;

use std::collections::BTreeMap;

use betterlite_server_base::error_body::ModelError;
use betterlite_server_base::model_query::read_query;
use serde::Serialize;

use self::values::{
    ALIASES_SIZE_BOUNDS, BOOL_PARSING, IntegerBounds, LIST_SIZE_BOUNDS, PAGE_BOUNDS, integer_param,
    issue,
};

pub const LIST_DEFAULT_PAGE: i64 = 1;
pub const LIST_DEFAULT_SIZE: i64 = 10;
pub const ALIASES_DEFAULT_SIZE: i64 = 50;
pub const MAX_PAGE_SIZE: i64 = 100;

// A query bool on the wire; the newtype keeps struct_excessive_bools off the parameter record
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyFlag(pub bool);

// one entry of the 422 detail: public_validation_errors keeps only these three fields of a pydantic error
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueryIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: [&'static str; 2],
    pub msg: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationBody {
    pub detail: Vec<QueryIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyListParams {
    pub page: i64,
    pub size: i64,
    pub user_id: Option<String>,
    pub team_id: Option<String>,
    pub organization_id: Option<String>,
    pub key_hash: Option<String>,
    pub key_alias: Option<String>,
    pub search: Option<String>,
    pub return_full_object: KeyFlag,
    pub include_team_keys: KeyFlag,
    pub include_created_by_keys: KeyFlag,
    pub sort_by: Option<String>,
    pub sort_order: String,
    pub expand: Vec<String>,
    pub status: Option<String>,
    pub project_id: Option<String>,
    pub access_group_id: Option<String>,
    pub agent_id: Option<String>,
    pub substring_matching: KeyFlag,
    pub expires: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliasesParams {
    pub page: i64,
    pub size: i64,
    pub search: Option<String>,
    pub team_id: Option<String>,
}

const LIST_FLAGS: [&str; 4] = [
    "return_full_object",
    "include_team_keys",
    "include_created_by_keys",
    "substring_matching",
];

// Starlette's query decoding: a repeated scalar keeps its last value, and the pairs come in wire order
fn query_values(raw: &str) -> BTreeMap<String, String> {
    form_urlencoded::parse(raw.as_bytes())
        .into_owned()
        .collect()
}

// a repeated list parameter keeps every value in order, which collecting into a map would drop
fn repeated_values(raw: &str, name: &str) -> Vec<String> {
    form_urlencoded::parse(raw.as_bytes())
        .filter(|(key, _)| key.as_ref() == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}

// page and size as each endpoint declares them, collecting both issues in signature order
fn page_and_size(
    values: &BTreeMap<String, String>,
    size_bounds: IntegerBounds,
    issues: &mut Vec<QueryIssue>,
) -> (i64, i64) {
    let page = integer_param(values.get("page").map(String::as_str), PAGE_BOUNDS, issues);
    let size = integer_param(values.get("size").map(String::as_str), size_bounds, issues);
    (page, size)
}

// the endpoint's parameters in signature order, collecting every issue the way FastAPI does
pub fn parse_key_list_query(raw: &str) -> Result<KeyListParams, Vec<QueryIssue>> {
    let values = query_values(raw);
    let mut issues = Vec::new();
    let (page, size) = page_and_size(&values, LIST_SIZE_BOUNDS, &mut issues);
    let flags = parse_flags(raw, &mut issues);
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(list_params(&values, raw, flags, page, size))
}

// the four boolean parameters, each unparsable value its own issue
fn parse_flags(raw: &str, issues: &mut Vec<QueryIssue>) -> [bool; 4] {
    match read_query(Some(raw), LIST_FLAGS) {
        Ok((_, flags)) => flags,
        Err(ModelError::InvalidFlags(names)) => {
            for name in names {
                issues.push(issue("bool_parsing", name, BOOL_PARSING));
            }
            [false; 4]
        }
        Err(ModelError::Detail(_, _) | ModelError::Unsupported(_)) => [false; 4],
    }
}

// every scalar keeps its last wire value; expand keeps every value in order
fn list_params(
    values: &BTreeMap<String, String>,
    raw: &str,
    flags: [bool; 4],
    page: i64,
    size: i64,
) -> KeyListParams {
    KeyListParams {
        page,
        size,
        user_id: values.get("user_id").cloned(),
        team_id: values.get("team_id").cloned(),
        organization_id: values.get("organization_id").cloned(),
        key_hash: values.get("key_hash").cloned(),
        key_alias: values.get("key_alias").cloned(),
        search: values.get("search").cloned(),
        return_full_object: KeyFlag(flags[0]),
        include_team_keys: KeyFlag(flags[1]),
        include_created_by_keys: KeyFlag(flags[2]),
        sort_by: values.get("sort_by").cloned(),
        sort_order: values
            .get("sort_order")
            .cloned()
            .unwrap_or_else(|| String::from("desc")),
        expand: repeated_values(raw, "expand"),
        status: values.get("status").cloned(),
        project_id: values.get("project_id").cloned(),
        access_group_id: values.get("access_group_id").cloned(),
        agent_id: values.get("agent_id").cloned(),
        substring_matching: KeyFlag(flags[3]),
        expires: values.get("expires").cloned(),
    }
}

pub fn parse_aliases_query(raw: &str) -> Result<AliasesParams, Vec<QueryIssue>> {
    let values = query_values(raw);
    let mut issues = Vec::new();
    let (page, size) = page_and_size(&values, ALIASES_SIZE_BOUNDS, &mut issues);
    if issues.is_empty() {
        Ok(AliasesParams {
            page,
            size,
            search: values.get("search").cloned(),
            team_id: values.get("team_id").cloned(),
        })
    } else {
        Err(issues)
    }
}

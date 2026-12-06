mod values;

use form_urlencoded;
use serde::Serialize;

use self::values::{
    ALIASES_SIZE_BOUNDS, LIST_SIZE_BOUNDS, PAGE_BOUNDS, boolean_param, integer_param,
};

pub const LIST_DEFAULT_PAGE: i64 = 1;
pub const LIST_DEFAULT_SIZE: i64 = 10;
pub const ALIASES_DEFAULT_SIZE: i64 = 50;
pub const MAX_PAGE_SIZE: i64 = 100;

// A query bool on the wire; the newtype keeps struct_excessive_bools off the parameter record
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyFlag(pub bool);

// one entry of FastAPI's request validation detail, in pydantic's field order
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueryIssue {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub loc: [&'static str; 2],
    pub msg: String,
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctx: Option<IssueContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ge: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub le: Option<i64>,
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

#[derive(Default)]
struct RawKeyListQuery {
    page: Option<String>,
    size: Option<String>,
    user_id: Option<String>,
    team_id: Option<String>,
    organization_id: Option<String>,
    key_hash: Option<String>,
    key_alias: Option<String>,
    search: Option<String>,
    return_full_object: Option<String>,
    include_team_keys: Option<String>,
    include_created_by_keys: Option<String>,
    sort_by: Option<String>,
    sort_order: Option<String>,
    expand: Vec<String>,
    status: Option<String>,
    project_id: Option<String>,
    access_group_id: Option<String>,
    agent_id: Option<String>,
    substring_matching: Option<String>,
    expires: Option<String>,
}

#[derive(Default)]
struct RawAliasesQuery {
    page: Option<String>,
    size: Option<String>,
    search: Option<String>,
    team_id: Option<String>,
}

// Starlette's query decoding: a repeated scalar keeps its last value and a repeated list keeps every value in order
fn decode_key_list(raw: &str) -> RawKeyListQuery {
    let mut query = RawKeyListQuery::default();
    for (name, value) in form_urlencoded::parse(raw.as_bytes()) {
        let text = value.into_owned();
        match name.as_ref() {
            "page" => query.page = Some(text),
            "size" => query.size = Some(text),
            "user_id" => query.user_id = Some(text),
            "team_id" => query.team_id = Some(text),
            "organization_id" => query.organization_id = Some(text),
            "key_hash" => query.key_hash = Some(text),
            "key_alias" => query.key_alias = Some(text),
            "search" => query.search = Some(text),
            "return_full_object" => query.return_full_object = Some(text),
            "include_team_keys" => query.include_team_keys = Some(text),
            "include_created_by_keys" => query.include_created_by_keys = Some(text),
            "sort_by" => query.sort_by = Some(text),
            "sort_order" => query.sort_order = Some(text),
            "expand" => query.expand.push(text),
            "status" => query.status = Some(text),
            "project_id" => query.project_id = Some(text),
            "access_group_id" => query.access_group_id = Some(text),
            "agent_id" => query.agent_id = Some(text),
            "substring_matching" => query.substring_matching = Some(text),
            "expires" => query.expires = Some(text),
            _ => {}
        }
    }
    query
}

fn decode_aliases(raw: &str) -> RawAliasesQuery {
    let mut query = RawAliasesQuery::default();
    for (name, value) in form_urlencoded::parse(raw.as_bytes()) {
        let text = value.into_owned();
        match name.as_ref() {
            "page" => query.page = Some(text),
            "size" => query.size = Some(text),
            "search" => query.search = Some(text),
            "team_id" => query.team_id = Some(text),
            _ => {}
        }
    }
    query
}

// the endpoint's parameters in signature order, collecting every issue the way FastAPI does
pub fn parse_key_list_query(raw: &str) -> Result<KeyListParams, Vec<QueryIssue>> {
    let query = decode_key_list(raw);
    let mut issues = Vec::new();
    let page = integer_param(query.page.as_deref(), PAGE_BOUNDS, &mut issues);
    let size = integer_param(query.size.as_deref(), LIST_SIZE_BOUNDS, &mut issues);
    let flags = boolean_flags(&query, &mut issues);
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(assemble_key_list(query, page, size, flags))
}

pub fn parse_aliases_query(raw: &str) -> Result<AliasesParams, Vec<QueryIssue>> {
    let query = decode_aliases(raw);
    let mut issues = Vec::new();
    let page = integer_param(query.page.as_deref(), PAGE_BOUNDS, &mut issues);
    let size = integer_param(query.size.as_deref(), ALIASES_SIZE_BOUNDS, &mut issues);
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(AliasesParams {
        page,
        size,
        search: query.search,
        team_id: query.team_id,
    })
}

struct KeyListFlags {
    return_full_object: KeyFlag,
    include_team_keys: KeyFlag,
    include_created_by_keys: KeyFlag,
    substring_matching: KeyFlag,
}

fn boolean_flags(query: &RawKeyListQuery, issues: &mut Vec<QueryIssue>) -> KeyListFlags {
    KeyListFlags {
        return_full_object: boolean_param(
            query.return_full_object.as_deref(),
            "return_full_object",
            issues,
        ),
        include_team_keys: boolean_param(
            query.include_team_keys.as_deref(),
            "include_team_keys",
            issues,
        ),
        include_created_by_keys: boolean_param(
            query.include_created_by_keys.as_deref(),
            "include_created_by_keys",
            issues,
        ),
        substring_matching: boolean_param(
            query.substring_matching.as_deref(),
            "substring_matching",
            issues,
        ),
    }
}

fn assemble_key_list(
    query: RawKeyListQuery,
    page: i64,
    size: i64,
    flags: KeyListFlags,
) -> KeyListParams {
    KeyListParams {
        page,
        size,
        user_id: query.user_id,
        team_id: query.team_id,
        organization_id: query.organization_id,
        key_hash: query.key_hash,
        key_alias: query.key_alias,
        search: query.search,
        return_full_object: flags.return_full_object,
        include_team_keys: flags.include_team_keys,
        include_created_by_keys: flags.include_created_by_keys,
        sort_by: query.sort_by,
        sort_order: query.sort_order.unwrap_or_else(|| String::from("desc")),
        expand: query.expand,
        status: query.status,
        project_id: query.project_id,
        access_group_id: query.access_group_id,
        agent_id: query.agent_id,
        substring_matching: flags.substring_matching,
        expires: query.expires,
    }
}

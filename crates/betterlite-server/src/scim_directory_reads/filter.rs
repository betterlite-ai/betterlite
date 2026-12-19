use std::sync::OnceLock;

use fancy_regex::Regex;

use super::error::ScimDirectoryError;

const GROUP_SEPARATOR: &str = "displayName eq ";
const GROUP_SUBSTRING: &str = "displayName eq";
const SCIM_EQ_PATTERN: &str = r#"(?i)\A[\s\x{1c}-\x{1f}]*([\p{L}\p{N}_.]+)[\s\x{1c}-\x{1f}]+eq[\s\x{1c}-\x{1f}]+(["']?)(.*?)\2[\s\x{1c}-\x{1f}]*$"#;
static SCIM_EQ_REGEX: OnceLock<Option<Regex>> = OnceLock::new();

// the pair LiteLLM's `_parse_scim_eq_filter` returns for the user directory
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScimEqFilter {
    pub attribute: String,
    pub value: String,
}

// `_TeamWhereConditions`: the team columns GET /Groups can filter on
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TeamWhereConditions {
    pub team_alias: Option<String>,
}

pub fn parse_scim_eq_filter(filter: &str) -> Option<ScimEqFilter> {
    let regex = SCIM_EQ_REGEX.get_or_init(|| Regex::new(SCIM_EQ_PATTERN).ok());
    let captures = regex.as_ref()?.captures(filter).ok()??;
    let attribute = captures.get(1)?.as_str();
    let value = captures.get(3)?.as_str();
    Some(ScimEqFilter {
        attribute: attribute.to_lowercase(),
        value: value.to_owned(),
    })
}

// Python's `split(separator)[1]`, which keeps the text between the first two separators
fn separated_alias(filter: &str) -> Option<&str> {
    let (_, after) = filter.split_once(GROUP_SEPARATOR)?;
    match after.split_once(GROUP_SEPARATOR) {
        Some((alias, _)) => Some(alias),
        None => Some(after),
    }
}

pub fn team_where_conditions(
    raw_filter: Option<&str>,
) -> Result<TeamWhereConditions, ScimDirectoryError> {
    let Some(text) = raw_filter else {
        return Ok(TeamWhereConditions::default());
    };
    if !text.contains(GROUP_SUBSTRING) {
        return Ok(TeamWhereConditions::default());
    }
    // the Python source indexes the split result, so its IndexError surfaces as the route's 500
    let alias = separated_alias(text).ok_or(ScimDirectoryError::GroupFilterSplit)?;
    Ok(TeamWhereConditions {
        team_alias: Some(
            alias
                .trim_matches(|character| character == '"' || character == '\'')
                .to_owned(),
        ),
    })
}

use super::error::ScimDirectoryError;

const EQ: &str = "eq";
const GROUP_SEPARATOR: &str = "displayName eq ";
const GROUP_SUBSTRING: &str = "displayName eq";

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

// Python's `\s` also matches the four separator control characters
const fn is_separator(character: char) -> bool {
    if character.is_whitespace() {
        return true;
    }
    matches!(character, '\u{1c}'..='\u{1f}')
}

// the leading `[\w.]+` stops at the first other character; an empty match fails the whitespace check
fn attribute_end(text: &str) -> usize {
    text.char_indices()
        .find(|(_, character)| {
            !(character.is_alphanumeric() || *character == '_' || *character == '.')
        })
        .map_or(text.len(), |(index, _)| index)
}

fn quoted_value(text: &str, quote: char) -> Option<&str> {
    for (index, character) in text.char_indices() {
        if character != quote {
            continue;
        }
        let value = text.get(..index)?;
        let tail = text.get(index.saturating_add(quote.len_utf8())..)?;
        if !value.contains('\n') && tail.chars().all(is_separator) {
            return Some(value);
        }
    }
    None
}

// group 3 of the Python pattern; a quote without a matching close backtracks to an unquoted value
fn scim_value(text: &str) -> Option<&str> {
    let Some(first) = text.chars().next() else {
        return Some("");
    };
    if first == '"' || first == '\'' {
        if let Some(value) = quoted_value(text.get(first.len_utf8()..)?, first) {
            return Some(value);
        }
    }
    let end = text.trim_end_matches(is_separator).len();
    let value = text.get(..end)?;
    if value.contains('\n') {
        return None;
    }
    Some(value)
}

pub fn parse_scim_eq_filter(filter: &str) -> Option<ScimEqFilter> {
    let text = filter.trim_start_matches(is_separator);
    let (attribute, rest) = text.split_at(attribute_end(text));
    let after_attribute = rest.trim_start_matches(is_separator);
    if after_attribute.len() == rest.len() {
        return None;
    }
    if !after_attribute.get(..EQ.len())?.eq_ignore_ascii_case(EQ) {
        return None;
    }
    let after_operator = after_attribute.get(EQ.len()..)?;
    let value_text = after_operator.trim_start_matches(is_separator);
    if value_text.len() == after_operator.len() {
        return None;
    }
    let value = scim_value(value_text)?;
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
    filter: Option<&str>,
) -> Result<TeamWhereConditions, ScimDirectoryError> {
    let Some(filter) = filter else {
        return Ok(TeamWhereConditions::default());
    };
    if !filter.contains(GROUP_SUBSTRING) {
        return Ok(TeamWhereConditions::default());
    }
    // the Python source indexes the split result, so its IndexError surfaces as the route's 500
    let alias = separated_alias(filter).ok_or(ScimDirectoryError::GroupFilterSplit)?;
    Ok(TeamWhereConditions {
        team_alias: Some(
            alias
                .trim_matches(|character| character == '"' || character == '\'')
                .to_owned(),
        ),
    })
}

use std::collections::BTreeMap;

use betterlite_server_management::user_activity::query::{
    BOOL_MESSAGE, INT_MESSAGE, QueryIssue, boolean, issue, parse_int_text,
};

pub(super) fn integer(
    values: &BTreeMap<String, String>,
    name: &'static str,
    issues: &mut Vec<QueryIssue>,
) -> Option<i64> {
    let text = values.get(name)?;
    let parsed = parse_int_text(text);
    if parsed.is_none() {
        issues.push(issue("int_parsing", name, INT_MESSAGE));
    }
    parsed
}

pub(super) fn flag(
    values: &BTreeMap<String, String>,
    name: &'static str,
    default: bool,
    issues: &mut Vec<QueryIssue>,
) -> bool {
    let Some(text) = values.get(name) else {
        return default;
    };
    let Some(parsed) = boolean(text) else {
        issues.push(issue("bool_parsing", name, BOOL_MESSAGE));
        return default;
    };
    parsed
}

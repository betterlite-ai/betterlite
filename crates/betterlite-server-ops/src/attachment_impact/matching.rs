use super::store::Row;
use betterlite_db::{
    budget_permission_rows::JsonData, key_repository::table::columns::TokenColumn,
};
use betterlite_routes::wildcard::route_matches_wildcard_pattern;
use std::collections::BTreeMap;

fn parse_metadata(raw: Option<&str>) -> BTreeMap<String, JsonData> {
    let Some(text) = raw else {
        return BTreeMap::new();
    };
    if let Ok(inner) = serde_json::from_str::<String>(text) {
        return serde_json::from_str(&inner).unwrap_or_default();
    }
    serde_json::from_str(text).unwrap_or_default()
}

pub(super) fn tags_of(raw: Option<&str>) -> Vec<String> {
    let Some(JsonData::Array(tags)) = parse_metadata(raw).remove("tags") else {
        return Vec::new();
    };
    tags.into_iter()
        .filter_map(|tag| {
            if let JsonData::String(value) = tag {
                Some(value)
            } else {
                None
            }
        })
        .collect()
}

pub(super) fn matches_any(alias: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| route_matches_wildcard_pattern(alias, pattern))
}

pub(super) fn filter_by_tags(rows: &[Row], patterns: &[String]) -> (Vec<String>, i64) {
    let mut names = Vec::new();
    let mut unnamed = 0_i64;
    for row in rows {
        if tags_of(row.metadata.as_deref())
            .iter()
            .any(|tag| matches_any(tag, patterns))
        {
            if row.alias.is_empty() {
                unnamed = unnamed.saturating_add(1);
            } else {
                names.push(row.alias.clone());
            }
        }
    }
    (names, unnamed)
}

pub(super) struct AliasFilter {
    pub condition: String,
    pub values: Vec<Vec<String>>,
}

pub(super) fn alias_filter(field: TokenColumn, patterns: &[String]) -> AliasFilter {
    let column = field.name();
    let mut exact = Vec::new();
    let mut prefixes = Vec::new();
    for pattern in patterns {
        if let Some(prefix) = pattern.strip_suffix('*') {
            let escaped = prefix
                .replace('\\', r"\\")
                .replace('%', r"\%")
                .replace('_', r"\_");
            prefixes.push(format!("{escaped}%"));
        } else {
            exact.push(pattern.clone());
        }
    }
    // LIKE ANY keeps the prefix order and bounds the number of bind parameters even for large lists.
    let mut clauses = Vec::new();
    let mut values = Vec::new();
    if !exact.is_empty() {
        clauses.push(format!("{column} = ANY($2)"));
        values.push(exact);
    }
    if !prefixes.is_empty() {
        let index = values.len().saturating_add(2);
        clauses.push(format!("{column} LIKE ANY(${index})"));
        values.push(prefixes);
    }
    if clauses.is_empty() {
        clauses.push(format!("{column} IS NOT NULL"));
    }
    AliasFilter {
        condition: clauses.join(" OR "),
        values,
    }
}

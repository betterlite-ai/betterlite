#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;

use super::{alias_listing_entries, alias_map, alias_target, caller_alias_maps};

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn alias_json(pairs: &[(&str, &str)]) -> Json {
    Json::Object(
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), text(value)))
            .collect(),
    )
}

fn entries(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(first, second)| ((*first).to_owned(), (*second).to_owned()))
        .collect()
}

#[test]
fn listing_names_caller_aliases_for_another_team_drop_team_map() {
    let key = alias_json(&[("a", "b"), ("c", "d")]);
    let team = alias_json(&[("team-alias", "a")]);
    let global = BTreeMap::from([("b".to_owned(), "c".to_owned())]);
    let other = caller_alias_maps(&key, &team, Some("team-a"), Some("team-b"), &global);
    assert_eq!(other.own.len(), 1);
    assert_eq!(other.own[0].get("a").map(String::as_str), Some("b"));
    assert!(other.own[0].get("team-alias").is_none());
    assert_eq!(alias_target("team-alias", &other, &BTreeSet::new()), None);
    assert_eq!(
        alias_target("a", &other, &BTreeSet::new()).as_deref(),
        Some("d")
    );
    let same = caller_alias_maps(&key, &team, Some("team-a"), Some("team-a"), &global);
    assert_eq!(
        alias_target("team-alias", &same, &BTreeSet::new()).as_deref(),
        Some("d")
    );
    let unlisted = caller_alias_maps(&key, &team, Some("team-a"), None, &global);
    assert_eq!(
        alias_target("team-alias", &unlisted, &BTreeSet::new()).as_deref(),
        Some("d")
    );
    let no_key_team = caller_alias_maps(&key, &team, None, Some("team-b"), &global);
    assert_eq!(
        alias_target("team-alias", &no_key_team, &BTreeSet::new()),
        None
    );
    let no_teams = caller_alias_maps(&key, &team, None, None, &global);
    assert_eq!(
        alias_target("team-alias", &no_teams, &BTreeSet::new()).as_deref(),
        Some("d")
    );
}

#[test]
fn listing_names_alias_rewrite_uses_team_key_global_key_order() {
    let key = alias_json(&[("intermediate", "global"), ("last", "final")]);
    let team = alias_json(&[("team", "intermediate")]);
    let global = BTreeMap::from([("global".to_owned(), "last".to_owned())]);
    let aliases = caller_alias_maps(&key, &team, Some("team-a"), Some("team-a"), &global);
    assert_eq!(
        alias_target("team", &aliases, &BTreeSet::new()).as_deref(),
        Some("final")
    );
    let listed = BTreeSet::from(["team".to_owned()]);
    assert_eq!(alias_target("team", &aliases, &listed), None);
    assert_eq!(alias_target("untouched", &aliases, &BTreeSet::new()), None);
}

#[test]
fn listing_names_alias_target_treats_listed_alias_key_as_listed() {
    let key = alias_json(&[("last", "final")]);
    let global = BTreeMap::from([("global".to_owned(), "last".to_owned())]);
    let aliases = caller_alias_maps(&key, &Json::Null, None, None, &global);
    assert_eq!(
        alias_target("last", &aliases, &BTreeSet::new()).as_deref(),
        Some("final")
    );
    let listed = BTreeSet::from(["last".to_owned()]);
    assert_eq!(alias_target("last", &aliases, &listed), None);
}

#[test]
fn listing_names_alias_map_drops_non_text_values_and_non_mappings() {
    let aliases = Json::Object(
        [
            ("valid".to_owned(), text("model")),
            ("empty".to_owned(), text("")),
            ("invalid".to_owned(), Json::Bool(true)),
        ]
        .into_iter()
        .collect(),
    );
    let mapped = alias_map(&aliases);
    assert_eq!(mapped.len(), 2);
    assert_eq!(mapped.get("valid").map(String::as_str), Some("model"));
    assert_eq!(mapped.get("empty").map(String::as_str), Some(""));
    assert!(mapped.get("invalid").is_none());
    assert!(alias_map(&Json::Null).is_empty());
    assert!(alias_map(&text("gpt-4o")).is_empty());
    assert!(alias_map(&Json::List(Vec::new())).is_empty());
}

#[test]
fn listing_names_alias_rows_add_targets_and_skip_existing_response_ids() {
    let team = alias_json(&[
        ("friendly", "gpt"),
        ("missing", "absent"),
        ("gpt", "other"),
        ("internal-alias", "internal"),
    ]);
    let aliases = caller_alias_maps(&Json::Null, &team, None, None, &BTreeMap::new());
    assert_eq!(
        alias_listing_entries(&[("gpt".to_owned(), "internal".to_owned())], &aliases),
        entries(&[
            ("gpt", "internal"),
            ("friendly", "internal"),
            ("internal-alias", "internal"),
        ])
    );
    let colliding = caller_alias_maps(
        &Json::Null,
        &alias_json(&[("gpt", "internal")]),
        None,
        None,
        &BTreeMap::new(),
    );
    assert_eq!(
        alias_listing_entries(&[("gpt".to_owned(), "internal".to_owned())], &colliding),
        entries(&[("gpt", "internal")])
    );
}

#[test]
fn listing_names_alias_rows_keep_first_seen_order_and_last_duplicate_entry() {
    let team = alias_json(&[("team-only", "gpt"), ("shared", "gpt")]);
    let key = alias_json(&[("key-only", "gpt"), ("shared", "other")]);
    let aliases = caller_alias_maps(&key, &team, None, None, &BTreeMap::new());
    let rows = alias_listing_entries(
        &[
            ("gpt".to_owned(), "first".to_owned()),
            ("gpt".to_owned(), "second".to_owned()),
        ],
        &aliases,
    );
    assert_eq!(
        rows,
        entries(&[
            ("gpt", "first"),
            ("gpt", "second"),
            ("team-only", "second"),
            ("shared", "second"),
            ("key-only", "second"),
        ])
    );
}

#[test]
fn listing_names_alias_rows_skip_self_and_cyclic_rewrites() {
    let team = alias_json(&[("same", "same"), ("cycle", "a")]);
    let key = alias_json(&[("a", "cycle")]);
    let aliases = caller_alias_maps(&key, &team, None, None, &BTreeMap::new());
    assert_eq!(
        alias_listing_entries(&[("gpt".to_owned(), "internal".to_owned())], &aliases),
        entries(&[("gpt", "internal")])
    );
    assert_eq!(alias_target("same", &aliases, &BTreeSet::new()), None);
    assert_eq!(alias_target("cycle", &aliases, &BTreeSet::new()), None);
}

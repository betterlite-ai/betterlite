#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;

use super::{internal_to_public, listing_entries, resolve_public_name};

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn entries(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(first, second)| ((*first).to_owned(), (*second).to_owned()))
        .collect()
}

fn deployment_with(name: &str, info: JsonObject) -> DeploymentSpec {
    DeploymentSpec::new(
        name.to_owned(),
        JsonObject::new(),
        info,
        JsonObject::new(),
        || "deployment-id".to_owned(),
    )
    .unwrap()
}

fn deployment(name: &str, team: &str, public: &str) -> DeploymentSpec {
    let mut info = JsonObject::new();
    info.insert("team_id".to_owned(), text(team));
    info.insert("team_public_model_name".to_owned(), text(public));
    deployment_with(name, info)
}

#[test]
fn listing_names_team_public_names_first_wins() {
    let rows = vec![
        deployment("model_name_team_a_fast", "team_a", "shared"),
        deployment("model_name_team_b_fast", "team_b", "shared"),
    ];
    let names = strings(&["model_name_team_a_fast", "model_name_team_b_fast"]);
    assert_eq!(
        listing_entries(&names, &rows, true),
        entries(&[("shared", "model_name_team_a_fast")])
    );
    let reversed = strings(&["model_name_team_b_fast", "model_name_team_a_fast"]);
    assert_eq!(
        listing_entries(&reversed, &rows, true),
        entries(&[("shared", "model_name_team_b_fast")])
    );
}

#[test]
fn listing_names_global_name_before_team_public_name_keeps_global() {
    let rows = vec![deployment("model_name_team_a_fast", "team_a", "shared")];
    let names = strings(&["shared", "model_name_team_a_fast"]);
    assert_eq!(
        listing_entries(&names, &rows, true),
        entries(&[("shared", "shared")])
    );
    let internal_first = strings(&["model_name_team_a_fast", "shared"]);
    assert_eq!(
        listing_entries(&internal_first, &rows, true),
        entries(&[("shared", "model_name_team_a_fast")])
    );
}

#[test]
fn listing_names_flag_off_lists_internal_keys_and_keeps_duplicates() {
    let rows = vec![deployment("model_name_team_a_fast", "team_a", "shared")];
    let names = strings(&["model_name_team_a_fast", "model_name_team_a_fast"]);
    assert!(internal_to_public(&rows, false).is_empty());
    let unmapped = entries(&[
        ("model_name_team_a_fast", "model_name_team_a_fast"),
        ("model_name_team_a_fast", "model_name_team_a_fast"),
    ]);
    assert_eq!(listing_entries(&names, &rows, false), unmapped);
    assert_eq!(listing_entries(&names, &[], true), unmapped);
    assert_eq!(
        listing_entries(&names, &rows, true),
        entries(&[("shared", "model_name_team_a_fast")])
    );
}

#[test]
fn listing_names_resolve_public_name_to_accessible_internal_key() {
    let rows = vec![
        deployment("model_name_team_a_fast", "team_a", "shared"),
        deployment("model_name_team_b_fast", "team_b", "shared"),
    ];
    let accessible_a = strings(&["model_name_team_a_fast"]);
    assert_eq!(
        resolve_public_name("shared", &accessible_a, &rows, true),
        "model_name_team_a_fast"
    );
    let accessible_b = strings(&["model_name_team_b_fast"]);
    assert_eq!(
        resolve_public_name("shared", &accessible_b, &rows, true),
        "model_name_team_b_fast"
    );
    let both = strings(&["model_name_team_b_fast", "model_name_team_a_fast"]);
    assert_eq!(
        resolve_public_name("shared", &both, &rows, true),
        "model_name_team_b_fast"
    );
}

#[test]
fn listing_names_resolve_public_name_leaves_other_names_unchanged() {
    let rows = vec![deployment("model_name_team_a_fast", "team_a", "shared")];
    let accessible = strings(&["global", "model_name_team_a_fast"]);
    assert_eq!(
        resolve_public_name("global", &accessible, &rows, true),
        "global"
    );
    assert_eq!(
        resolve_public_name("outside", &accessible, &rows, true),
        "outside"
    );
    let only_global = strings(&["global"]);
    assert_eq!(
        resolve_public_name("shared", &only_global, &rows, true),
        "shared"
    );
    assert_eq!(
        resolve_public_name("model_name_team_a_fast", &accessible, &rows, true),
        "model_name_team_a_fast"
    );
    assert_eq!(
        resolve_public_name("shared", &accessible, &rows, false),
        "shared"
    );
}

#[test]
fn listing_names_duplicate_internal_key_uses_last_deployment_public_name() {
    let rows = vec![
        deployment("model_name_team_a_fast", "team_a", "first"),
        deployment("model_name_team_a_fast", "team_a", "second"),
    ];
    let internal = internal_to_public(&rows, true);
    assert_eq!(
        internal.get("model_name_team_a_fast").map(String::as_str),
        Some("second")
    );
    let names = strings(&["model_name_team_a_fast"]);
    assert_eq!(
        listing_entries(&names, &rows, true),
        entries(&[("second", "model_name_team_a_fast")])
    );
    assert_eq!(
        resolve_public_name("second", &names, &rows, true),
        "model_name_team_a_fast"
    );
    assert_eq!(resolve_public_name("first", &names, &rows, true), "first");
}

#[test]
fn listing_names_require_team_scoped_model_name_prefix() {
    let rows = vec![
        deployment("model_name_team_b_wrong", "team_a", "public"),
        deployment("model_name_team_ab_wrong", "team_a", "public"),
        deployment("model_name_team_a", "team_a", "public"),
        deployment("model_name_team_a_valid", "team_a", "public"),
    ];
    let names = rows
        .iter()
        .map(|row| row.model_name.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        listing_entries(&names, &rows, true),
        entries(&[
            ("model_name_team_b_wrong", "model_name_team_b_wrong"),
            ("model_name_team_ab_wrong", "model_name_team_ab_wrong"),
            ("model_name_team_a", "model_name_team_a"),
            ("public", "model_name_team_a_valid"),
        ])
    );
}

#[test]
fn listing_names_require_present_non_empty_text_metadata() {
    let mut missing_public = JsonObject::new();
    missing_public.insert("team_id".to_owned(), text("team_a"));
    let mut nontext_team = missing_public.clone();
    nontext_team.insert("team_id".to_owned(), Json::Bool(true));
    nontext_team.insert("team_public_model_name".to_owned(), text("public"));
    let mut nontext_public = missing_public.clone();
    nontext_public.insert("team_public_model_name".to_owned(), Json::Bool(true));
    let rows = vec![
        deployment("model_name_team_a_blank_public", "team_a", ""),
        deployment("model_name__blank_team", "", "public"),
        deployment_with("model_name_team_a_missing", missing_public),
        deployment_with("model_name_team_a_nontext_team", nontext_team),
        deployment_with("model_name_team_a_nontext_public", nontext_public),
        deployment("model_name_team_a_valid", "team_a", "public"),
    ];
    let names = rows
        .iter()
        .map(|row| row.model_name.clone())
        .collect::<Vec<_>>();
    assert_eq!(
        listing_entries(&names, &rows, true),
        entries(&[
            (
                "model_name_team_a_blank_public",
                "model_name_team_a_blank_public"
            ),
            ("model_name__blank_team", "model_name__blank_team"),
            ("model_name_team_a_missing", "model_name_team_a_missing"),
            (
                "model_name_team_a_nontext_team",
                "model_name_team_a_nontext_team"
            ),
            (
                "model_name_team_a_nontext_public",
                "model_name_team_a_nontext_public"
            ),
            ("public", "model_name_team_a_valid"),
        ])
    );
}

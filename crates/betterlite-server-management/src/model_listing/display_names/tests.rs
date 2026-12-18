#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::configured_display_names;

fn info(name: Json) -> JsonObject {
    let mut info = JsonObject::new();
    info.insert("display_name".to_owned(), name);
    info
}

fn lookup(pairs: &[(&str, Json)]) -> BTreeMap<String, JsonObject> {
    pairs
        .iter()
        .map(|(model, model_info)| ((*model).to_owned(), info(model_info.clone())))
        .collect()
}

fn entries(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(first, second)| ((*first).to_owned(), (*second).to_owned()))
        .collect()
}

#[test]
fn listing_names_omit_blank_and_non_text_display_names() {
    let names = lookup(&[
        ("blank", Json::Text("  ".to_owned())),
        ("empty", Json::Text(String::new())),
        ("number", Json::Bool(true)),
        ("missing", Json::Null),
        ("named", Json::Text(" Model A ".to_owned())),
    ]);
    let configured = configured_display_names(
        &entries(&[
            ("public-blank", "blank"),
            ("public-empty", "empty"),
            ("public-number", "number"),
            ("public-missing", "missing"),
            ("public-named", "named"),
            ("public-unknown", "unknown"),
        ]),
        &names,
    );
    assert_eq!(configured.len(), 1);
    assert_eq!(
        configured.get("public-named").map(String::as_str),
        Some(" Model A ")
    );
}

#[test]
fn listing_names_lookup_display_names_by_internal_lookup_id() {
    let names = lookup(&[
        ("public-id", Json::Text("wrong".to_owned())),
        ("internal-id", Json::Text("right".to_owned())),
    ]);
    let configured = configured_display_names(&entries(&[("public-id", "internal-id")]), &names);
    assert_eq!(
        configured.get("public-id").map(String::as_str),
        Some("right")
    );
    assert_eq!(configured.len(), 1);
}

#[test]
fn listing_names_display_name_needs_an_existing_lookup_id_entry() {
    let names = lookup(&[("public-id", Json::Text("response".to_owned()))]);
    let configured = configured_display_names(&entries(&[("public-id", "internal-id")]), &names);
    assert!(configured.is_empty());
    let no_name = JsonObject::new();
    let unrelated = [("internal-id".to_owned(), no_name)]
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    assert!(
        configured_display_names(&entries(&[("public-id", "internal-id")]), &unrelated).is_empty()
    );
}

#[test]
fn listing_names_duplicate_response_id_keeps_last_display_name() {
    let names = lookup(&[
        ("first-internal", Json::Text("First".to_owned())),
        ("second-internal", Json::Text("Second".to_owned())),
    ]);
    let configured = configured_display_names(
        &entries(&[
            ("public-id", "first-internal"),
            ("public-id", "second-internal"),
        ]),
        &names,
    );
    assert_eq!(configured.len(), 1);
    assert_eq!(
        configured.get("public-id").map(String::as_str),
        Some("Second")
    );
}

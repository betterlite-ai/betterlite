#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::{object, text};
use crate::model_effective_fields::effective::effective_complexity_config;

fn jev_transport(entries: Vec<(&str, Json)>) -> Json {
    Json::Object(object(vec![
        ("classifier_type", text("jev")),
        ("jev_classifier_config", Json::Object(object(entries))),
    ]))
}

fn jev(base: Option<&str>, key: Option<&str>, model: &str) -> Json {
    let mut entries = vec![("model", text(model))];
    if let Some(base_url) = base {
        entries.push(("api_base", text(base_url)));
    }
    if let Some(api_key) = key {
        entries.push(("api_key", text(api_key)));
    }
    jev_transport(entries)
}

fn config(value: Json) -> JsonObject {
    object(vec![("complexity_router_config", value)])
}

fn merged_transport(config: &Json) -> JsonObject {
    let Json::Object(fields) = config else {
        panic!("the merged config stays an object");
    };
    let Some(Json::Object(transport)) = fields.get("jev_classifier_config") else {
        panic!("the merged config keeps its jev transport");
    };
    transport.clone()
}

#[test]
fn stored_config_survives_an_omitted_patch() {
    let stored = config(text("stored"));
    assert_eq!(
        effective_complexity_config(Some(&object(vec![])), Some(&stored)),
        Some(text("stored"))
    );
    assert_eq!(
        effective_complexity_config(None, Some(&stored)),
        Some(text("stored"))
    );
}

#[test]
fn null_config_reads_as_absent() {
    let stored = config(text("stored"));
    let incoming = config(Json::Null);
    assert_eq!(
        effective_complexity_config(Some(&incoming), Some(&stored)),
        Some(text("stored"))
    );
    assert_eq!(
        effective_complexity_config(Some(&object(vec![])), Some(&config(Json::Null))),
        None
    );
    assert_eq!(effective_complexity_config(None, None), None);
}

#[test]
fn non_jev_config_is_taken_as_sent() {
    let supplied = config(text("regex"));
    let stored = config(jev(Some("https://base"), Some("secret"), "old"));
    assert_eq!(
        effective_complexity_config(Some(&supplied), Some(&stored)),
        Some(text("regex"))
    );
}

#[test]
fn jev_keeps_the_stored_transport() {
    let supplied = config(jev(None, None, "new"));
    let stored = config(jev_transport(vec![
        ("api_base", text("https://base")),
        ("api_key", text("secret")),
        ("model", text("old")),
        ("verbosity", text("debug")),
    ]));
    let merged =
        effective_complexity_config(Some(&supplied), Some(&stored)).expect("the jev config merges");
    let transport = merged_transport(&merged);
    assert_eq!(transport.get("api_base"), Some(&text("https://base")));
    assert_eq!(transport.get("api_key"), Some(&text("secret")));
    assert_eq!(transport.get("model"), Some(&text("new")));
    assert!(
        !transport.contains_key("verbosity"),
        "only the transport fields carry over"
    );
}

#[test]
fn same_base_keeps_the_stored_key() {
    let supplied = config(jev(Some("https://same"), None, "new"));
    let stored = config(jev(Some("https://same"), Some("secret"), "old"));
    let merged =
        effective_complexity_config(Some(&supplied), Some(&stored)).expect("the jev config merges");
    let transport = merged_transport(&merged);
    assert_eq!(transport.get("api_base"), Some(&text("https://same")));
    assert_eq!(transport.get("api_key"), Some(&text("secret")));
}

#[test]
fn changed_base_drops_the_stored_key() {
    let supplied = config(jev(Some("https://new"), None, "new"));
    let stored = config(jev(Some("https://old"), Some("secret"), "old"));
    let merged =
        effective_complexity_config(Some(&supplied), Some(&stored)).expect("the jev config merges");
    let transport = merged_transport(&merged);
    assert_eq!(transport.get("api_base"), Some(&text("https://new")));
    assert!(!transport.contains_key("api_key"));
}

#[test]
fn null_base_matches_an_absent_stored_base() {
    let supplied = config(jev_transport(vec![
        ("api_base", Json::Null),
        ("model", text("new")),
    ]));
    let stored = config(jev(None, Some("secret"), "old"));
    let merged =
        effective_complexity_config(Some(&supplied), Some(&stored)).expect("the jev config merges");
    let transport = merged_transport(&merged);
    assert_eq!(transport.get("api_base"), Some(&Json::Null));
    assert_eq!(transport.get("api_key"), Some(&text("secret")));
}

#[test]
fn a_null_base_matches_a_stored_null_base() {
    let supplied = config(jev_transport(vec![
        ("api_base", Json::Null),
        ("model", text("new")),
    ]));
    let stored = config(jev_transport(vec![
        ("api_base", Json::Null),
        ("api_key", text("secret")),
        ("model", text("old")),
    ]));
    let merged =
        effective_complexity_config(Some(&supplied), Some(&stored)).expect("the jev config merges");
    let transport = merged_transport(&merged);
    assert_eq!(transport.get("api_key"), Some(&text("secret")));
}

#[test]
fn a_config_without_a_jev_transport_is_taken_as_sent() {
    let supplied = config(jev(None, None, "new"));
    let stored = config(Json::Object(object(vec![
        ("classifier_type", text("jev")),
        ("jev_classifier_config", text("not an object")),
    ])));
    assert_eq!(
        effective_complexity_config(Some(&supplied), Some(&stored)),
        Some(jev(None, None, "new"))
    );
    let bare = config(Json::Object(object(vec![("classifier_type", text("jev"))])));
    assert_eq!(
        effective_complexity_config(Some(&bare), Some(&stored)),
        Some(Json::Object(object(vec![
            ("classifier_type", text("jev"),)
        ])))
    );
}

#[test]
fn a_stored_non_jev_config_is_taken_as_sent() {
    let stored = config(Json::Object(object(vec![
        ("classifier_type", text("regex")),
        (
            "jev_classifier_config",
            Json::Object(object(vec![("api_base", text("https://stored"))])),
        ),
    ])));
    let supplied = config(jev(None, None, "new"));
    assert_eq!(
        effective_complexity_config(Some(&supplied), Some(&stored)),
        Some(jev(None, None, "new"))
    );
}

#[test]
fn only_two_jev_configs_merge() {
    let stored = config(jev_transport(vec![
        ("classifier_type", text("regex")),
        (
            "jev_classifier_config",
            Json::Object(object(vec![("api_base", text("https://stored"))])),
        ),
    ]));
    let supplied = config(jev(None, None, "new"));
    assert_eq!(
        effective_complexity_config(Some(&supplied), Some(&stored)),
        Some(jev(None, None, "new"))
    );

    let supplied_non_jev = Json::Object(object(vec![
        ("classifier_type", text("regex")),
        (
            "jev_classifier_config",
            Json::Object(object(vec![("api_base", text("https://supplied"))])),
        ),
    ]));
    let stored_jev = config(jev(Some("https://stored"), Some("secret"), "old"));
    assert_eq!(
        effective_complexity_config(Some(&config(supplied_non_jev.clone())), Some(&stored_jev)),
        Some(supplied_non_jev)
    );
}

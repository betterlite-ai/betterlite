#![cfg(test)]

use betterlite_auth::auth_model_lists::wildcard::DeploymentLookup as _;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use super::{RowLookup, info_text, proxy_model_names};

fn deployment(name: &str, model: &str, info: &[(&str, &str)]) -> JsonObject {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    let mut model_info = JsonObject::new();
    for (key, value) in info {
        model_info.insert((*key).to_owned(), Json::Text((*value).to_owned()));
    }
    let mut row = JsonObject::new();
    row.insert("model_name".to_owned(), Json::Text(name.to_owned()));
    row.insert("litellm_params".to_owned(), Json::Object(params));
    row.insert("model_info".to_owned(), Json::Object(model_info));
    row
}

#[test]
fn info_text_skips_absent_empty_and_non_text_values() {
    let mut info = JsonObject::new();
    info.insert("present".to_owned(), Json::Text("value".to_owned()));
    info.insert("empty".to_owned(), Json::Text(String::new()));
    info.insert("number".to_owned(), Json::Number(Number::from(1_u8)));
    assert_eq!(info_text(&info, "present"), Some("value"));
    assert_eq!(info_text(&info, "empty"), None);
    assert_eq!(info_text(&info, "number"), None);
    assert_eq!(info_text(&info, "absent"), None);
}

#[test]
fn proxy_model_names_keep_each_name_once_in_order() {
    let rows = vec![
        deployment("first", "openai/gpt-4o", &[]),
        deployment("second", "openai/gpt-4o", &[]),
        deployment("first", "openai/gpt-4o", &[]),
        deployment("internal", "openai/gpt-4o", &[("team_id", "team-a")]),
    ];
    assert_eq!(proxy_model_names(&rows), vec!["first", "second"]);
}

#[test]
fn proxy_model_names_read_an_empty_team_id_as_unscoped() {
    let rows = vec![
        deployment("plain", "openai/gpt-4o", &[]),
        deployment("blank-team", "openai/gpt-4o", &[("team_id", "")]),
        deployment("internal", "openai/gpt-4o", &[("team_id", "team-a")]),
    ];
    assert_eq!(proxy_model_names(&rows), vec!["plain", "blank-team"]);
}

#[test]
fn model_rows_answers_the_rows_serving_a_name() {
    let rows = vec![
        deployment("first", "openai/gpt-4o", &[]),
        deployment(
            "model_name_team-a_7",
            "openai/gpt-4o-mini",
            &[
                ("team_id", "team-a"),
                ("team_public_model_name", "public-model"),
            ],
        ),
    ];
    let lookup = RowLookup { rows: &rows };
    assert_eq!(lookup.model_rows("first", None).unwrap().len(), 1);
    assert!(lookup.model_rows("other", None).unwrap().is_empty());
    assert_eq!(
        lookup
            .model_rows("public-model", Some("team-a"))
            .unwrap()
            .len(),
        1
    );
    assert!(
        lookup
            .model_rows("other", Some("team-a"))
            .unwrap()
            .is_empty()
    );
    assert!(
        lookup
            .model_rows("model_name_team-a_7", None)
            .unwrap()
            .is_empty()
    );
}

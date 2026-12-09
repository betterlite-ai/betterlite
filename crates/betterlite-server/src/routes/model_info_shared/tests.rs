#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::spec_of_row;

#[test]
fn the_spec_carries_only_the_top_level_extras() {
    let mut info = JsonObject::new();
    info.insert("id".to_owned(), Json::Text("id-first".to_owned()));
    info.insert("nullable".to_owned(), Json::Null);
    let mut row = JsonObject::new();
    row.insert("model_name".to_owned(), Json::Text("first".to_owned()));
    row.insert("litellm_params".to_owned(), Json::Object(JsonObject::new()));
    row.insert("model_info".to_owned(), Json::Object(info));
    row.insert("openai_client".to_owned(), Json::Text("None".to_owned()));
    let spec = spec_of_row(&row).expect("spec");
    assert_eq!(spec.model_name.as_str(), "first");
    assert_eq!(
        spec.extra.get("openai_client"),
        Some(&Json::Text("None".to_owned()))
    );
    assert!(spec.extra.get("model_name").is_none());
    assert!(spec.extra.get("litellm_params").is_none());
    assert!(spec.extra.get("model_info").is_none());
    // DeploymentSpec::new drops nulls, and the listing keeps an enriched model_info's null keys
    assert!(matches!(spec.model_info.get("nullable"), Some(Json::Null)));
}

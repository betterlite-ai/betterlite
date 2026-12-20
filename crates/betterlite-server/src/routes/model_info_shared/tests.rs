#![cfg(test)]

use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_server_management::model_info_v1::error::ModelInfoError;
use betterlite_server_management::model_info_v2::error::ModelInfoV2Error;

use super::{SpecOfRowError, prepare_management, spec_of_row};
use crate::routes::tests::empty_config;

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

#[test]
fn a_spec_error_carries_the_status_and_message_each_route_answers() {
    let message = "litellm_params is not an object".to_owned();
    let v1 = ModelInfoError::from(SpecOfRowError(message.clone()));
    assert_eq!(v1.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(v1.detail, Json::Text(message.clone()));
    let v2 = ModelInfoV2Error::from(SpecOfRowError(message.clone()));
    match v2 {
        ModelInfoV2Error::Detail { status, detail } => {
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(detail, Json::Text(message));
        }
        ModelInfoV2Error::DatabaseUnavailable | ModelInfoV2Error::Internal(_) => {
            panic!("a spec error answers the detail envelope")
        }
    }
}

#[test]
fn managed_entries_get_an_id_and_lose_their_api_key() {
    let config = empty_config();
    let mut params = JsonObject::new();
    params.insert("api_key".to_owned(), Json::Text("sk-secret".to_owned()));
    let mut entries = vec![ModelEntry {
        model_name: "chat".to_owned(),
        litellm_params: params,
        model_info: JsonObject::new(),
        extra: JsonObject::new(),
    }];
    prepare_management(&config, &mut entries);
    assert!(entries[0].model_info.contains_key("id"));
    assert!(!entries[0].litellm_params.contains_key("api_key"));
}

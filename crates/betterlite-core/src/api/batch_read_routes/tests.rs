#![cfg(test)]

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::input::{model_read_data, read_input};
use super::{BatchReadIds, BatchReadPlan, BatchReadProviders, plan};
use crate::api::batch_provider_read::BatchReadProvider;

fn unified(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(text)
}

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

fn providers(path: Option<&str>, header: Option<&str>, query: Option<&str>) -> BatchReadProviders {
    BatchReadProviders {
        path: path.map(str::to_owned),
        header: header.map(str::to_owned),
        query: query.map(str::to_owned),
    }
}

#[test]
fn ids_of_an_executed_unified_batch() {
    let id = unified("litellm_proxy;model_id:deploy_a;llm_batch_id:litellm_batch_missing");
    let ids = BatchReadIds::of(&id);
    assert_eq!(ids.unified_model_id.as_deref(), Some("deploy_a"));
    assert!(ids.executed);
    assert!(ids.model_from_id.is_none());
}

#[test]
fn ids_of_a_provider_unified_batch() {
    let id = unified("litellm_proxy;model_id:deploy_a;llm_batch_id:batch_a");
    let ids = BatchReadIds::of(&id);
    assert_eq!(ids.unified_model_id.as_deref(), Some("deploy_a"));
    assert!(!ids.executed);
}

#[test]
fn ids_of_a_raw_batch() {
    assert_eq!(BatchReadIds::of("batch_a"), BatchReadIds::default());
}

#[test]
fn ids_of_a_model_encoded_batch() {
    let ids = BatchReadIds::of("batch_bGl0ZWxsbTpiYXRjaF9hO21vZGVsLGJhdGNoLW1vZGVs");
    assert_eq!(ids.model_from_id.as_deref(), Some("batch-model"));
    assert!(ids.unified_batch_id.is_none());
}

#[rstest]
#[case::path_first(Some("openai"), Some("azure"), Some("bedrock"), "openai")]
#[case::header_beats_query(None, Some("openai"), Some("azure"), "openai")]
#[case::query_alone(None, None, Some("openai"), "openai")]
#[case::empty_path_skipped(Some(""), Some("azure"), None, "azure")]
fn plan_provider_order(
    #[case] path: Option<&str>,
    #[case] header: Option<&str>,
    #[case] query: Option<&str>,
    #[case] expected: &str,
) {
    let chosen = plan(
        &BatchReadIds::default(),
        None,
        providers(path, header, query),
    );
    assert_eq!(
        chosen,
        BatchReadPlan::Provider {
            requested: Some(expected.to_owned()),
            provider: expected.to_owned(),
        }
    );
}

// LiteLLM's `provider or header or query` yields the last operand, so only an empty query survives as a request
#[rstest]
#[case::empty_query(None, None, Some(""), Some(""))]
#[case::empty_header_then_empty_query(None, Some(""), Some(""), Some(""))]
#[case::empty_path_alone(Some(""), None, None, None)]
#[case::empty_header_alone(None, Some(""), None, None)]
fn plan_keeps_an_empty_query_as_given(
    #[case] path: Option<&str>,
    #[case] header: Option<&str>,
    #[case] query: Option<&str>,
    #[case] requested: Option<&str>,
) {
    let chosen = plan(
        &BatchReadIds::default(),
        None,
        providers(path, header, query),
    );
    assert_eq!(
        chosen,
        BatchReadPlan::Provider {
            requested: requested.map(str::to_owned),
            provider: String::from("openai"),
        }
    );
}

#[test]
fn plan_defaults_to_openai_with_nothing_requested() {
    let chosen = plan(
        &BatchReadIds::default(),
        Some(false),
        providers(None, None, None),
    );
    assert_eq!(
        chosen,
        BatchReadPlan::Provider {
            requested: None,
            provider: String::from("openai"),
        }
    );
}

#[rstest]
#[case::loadbalancing(Some(true), "batch_a")]
#[case::unified(
    None,
    "bGl0ZWxsbV9wcm94eTttb2RlbF9pZDpkZXBsb3lfYTtsbG1fYmF0Y2hfaWQ6YmF0Y2hfYQ"
)]
fn plan_router(#[case] loadbalancing: Option<bool>, #[case] batch_id: &str) {
    let chosen = plan(
        &BatchReadIds::of(batch_id),
        loadbalancing,
        providers(Some("openai"), None, None),
    );
    assert_eq!(chosen, BatchReadPlan::Router);
}

#[test]
fn plan_model_comes_first() {
    let ids = BatchReadIds::of("batch_bGl0ZWxsbTpiYXRjaF9hO21vZGVsLGJhdGNoLW1vZGVs");
    let chosen = plan(&ids, Some(true), providers(Some("azure"), None, None));
    assert_eq!(
        chosen,
        BatchReadPlan::Model {
            model: String::from("batch-model"),
        }
    );
}

#[test]
fn read_input_takes_its_keywords_by_name() {
    let data = object(
        r#"{"batch_id":"batch_a","api_key":"sk-x","timeout":30,"litellm_metadata":{"model_group":"g"},"model_info":{"id":"d"},"proxy_server_request":{}}"#,
    );
    let input = read_input(&data, "openai").unwrap();
    assert_eq!(input.batch_id, "batch_a");
    assert_eq!(input.provider, BatchReadProvider::OpenAi);
    assert!(input.aretrieve_batch);
    assert!(input.optional_params.api_key.is_some());
    assert!(input.optional_params.timeout.is_some());
}

#[test]
fn model_read_data_moves_the_file_id() {
    let mut data = object(r#"{"file_id":"batch_a","litellm_metadata":{"model_group":"kept"}}"#);
    model_read_data(&mut data, "batch_original", "batch-model").unwrap();
    assert!(!data.contains_key("file_id"));
    assert_eq!(
        data.get("batch_id"),
        Some(&Json::Text(String::from("batch_a")))
    );
    assert_eq!(
        data.get("model"),
        Some(&Json::Text(String::from("batch-model")))
    );
    let Some(Json::Object(metadata)) = data.get("litellm_metadata") else {
        panic!("the metadata stays an object");
    };
    assert_eq!(
        metadata.get("model_group"),
        Some(&Json::Text(String::from("kept")))
    );
}

#[test]
fn model_read_data_names_the_group_when_absent() {
    let mut data = JsonObject::new();
    model_read_data(&mut data, "batch_original", "batch-model").unwrap();
    assert_eq!(
        data.get("batch_id"),
        Some(&Json::Text(String::from("batch_original")))
    );
    let Some(Json::Object(metadata)) = data.get("litellm_metadata") else {
        panic!("the metadata is created");
    };
    assert_eq!(
        metadata.get("model_group"),
        Some(&Json::Text(String::from("batch-model")))
    );
}

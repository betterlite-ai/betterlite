#![cfg(test)]

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::{BatchCancelPlan, BatchCancelProviders, plan, routed_cancel_data};
use crate::api::batch_read_routes::BatchReadIds;
use crate::api::batch_read_routes::input::batch_id_from_file_id;
use crate::api::file_routing_ids::error::FileRoutingIdsError;

const MODEL_ENCODED: &str = "batch_bGl0ZWxsbTpiYXRjaF9hO21vZGVsLGJhdGNoLW1vZGVs";

fn unified(text: &str) -> String {
    URL_SAFE_NO_PAD.encode(text)
}

// cancel_batch reads `provider or body or header or query`, so the body outranks the header, unlike the file routes
#[rstest]
#[case::path_beats_the_rest(
    Some("openai"),
    Some("azure"),
    Some("azure"),
    Some("azure"),
    Some("openai"),
    "openai"
)]
#[case::body_beats_header_and_query(
    None,
    Some("openai"),
    Some("azure"),
    Some("azure"),
    Some("openai"),
    "openai"
)]
#[case::header_beats_query(None, None, Some("openai"), Some("azure"), Some("openai"), "openai")]
#[case::query_alone(None, None, None, Some("openai"), Some("openai"), "openai")]
#[case::empty_path_and_body_fall_through(
    Some(""),
    Some(""),
    Some("azure"),
    None,
    Some("azure"),
    "azure"
)]
#[case::empty_query_still_requests(None, Some(""), None, Some(""), Some(""), "openai")]
#[case::nothing_requested(None, None, None, None, None, "openai")]
fn cancellation_provider_precedence(
    #[case] path: Option<&str>,
    #[case] body: Option<&str>,
    #[case] header: Option<&str>,
    #[case] query: Option<&str>,
    #[case] requested: Option<&str>,
    #[case] provider: &str,
) {
    let providers = BatchCancelProviders {
        path: path.map(str::to_owned),
        body: body.map(str::to_owned),
        header: header.map(str::to_owned),
        query: query.map(str::to_owned),
    };
    let chosen = plan(&BatchReadIds::of("batch_a"), providers);
    assert_eq!(
        chosen,
        BatchCancelPlan::Provider {
            requested: requested.map(str::to_owned),
            provider: provider.to_owned(),
        }
    );
}

#[test]
fn encoded_cancel_model_comes_first() {
    let chosen = plan(
        &BatchReadIds::of(MODEL_ENCODED),
        BatchCancelProviders {
            path: Some(String::from("azure")),
            body: Some(String::from("azure")),
            header: None,
            query: None,
        },
    );
    assert_eq!(
        chosen,
        BatchCancelPlan::Model {
            model: String::from("batch-model"),
        }
    );
}

#[test]
fn executed_cancel_takes_the_runner_branch() {
    let id = unified("litellm_proxy;model_id:deploy_a;llm_batch_id:litellm_batch_missing");
    let chosen = plan(&BatchReadIds::of(&id), BatchCancelProviders::default());
    assert_eq!(chosen, BatchCancelPlan::Executed);
}

#[rstest]
#[case::with_model(
    "litellm_proxy;model_id:deploy_a;llm_batch_id:batch_a",
    Some("deploy_a")
)]
#[case::without_model("litellm_proxy;llm_batch_id:batch_a", None)]
fn unified_cancel_routes_to_the_router(#[case] decoded: &str, #[case] model_id: Option<&str>) {
    let chosen = plan(
        &BatchReadIds::of(&unified(decoded)),
        BatchCancelProviders {
            path: Some(String::from("openai")),
            body: None,
            header: None,
            query: None,
        },
    );
    assert_eq!(
        chosen,
        BatchCancelPlan::Router {
            model_id: model_id.map(str::to_owned),
        }
    );
}

#[test]
fn unified_cancel_data_names_the_deployment_then_the_batch() {
    let mut data = JsonObject::new();
    data.insert(
        String::from("batch_id"),
        Json::Text(String::from("encoded")),
    );
    let decoded = "litellm_proxy;model_id:deploy_a;llm_batch_id:batch_a;extra";
    routed_cancel_data(&mut data, decoded, "deploy_a").unwrap();
    let keys: Vec<&str> = data.keys().map(String::as_str).collect();
    assert_eq!(keys, ["batch_id", "model"]);
    assert_eq!(
        data.get("batch_id"),
        Some(&Json::Text(String::from("batch_a")))
    );
    assert_eq!(
        data.get("model"),
        Some(&Json::Text(String::from("deploy_a")))
    );
}

// get_batch_id_from_unified_batch_id raises when the decoded id has no batch field, after data["model"] is set
#[test]
fn unified_cancel_data_keeps_the_extraction_error() {
    let mut data = JsonObject::new();
    let error = routed_cancel_data(&mut data, "litellm_proxy;model_id:deploy_a", "deploy_a");
    assert_eq!(error, Err(FileRoutingIdsError::MissingBatchMarker));
    assert_eq!(
        data.get("model"),
        Some(&Json::Text(String::from("deploy_a")))
    );
    assert!(!data.contains_key("batch_id"));
}

#[rstest]
#[case::moved(Some("batch_a"), "batch_a")]
#[case::original(None, "batch_original")]
fn encoded_cancel_credentials_move_the_file_id(
    #[case] file_id: Option<&str>,
    #[case] expected: &str,
) {
    let mut data = JsonObject::new();
    if let Some(id) = file_id {
        data.insert(String::from("file_id"), Json::Text(id.to_owned()));
    }
    batch_id_from_file_id(&mut data, "batch_original");
    assert!(!data.contains_key("file_id"));
    assert!(!data.contains_key("model"));
    assert_eq!(data.get("batch_id"), Some(&Json::Text(expected.to_owned())));
}

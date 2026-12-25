#![cfg(test)]

use axum::body::to_bytes;
use betterlite_config::sections::settings::JsonValue;
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::Answer;

#[rstest]
#[case::fallback(
    r#"{"additional_headers":{"x-litellm-attempted-fallbacks":1}}"#,
    "provider"
)]
#[case::no_fallback(
    r#"{"additional_headers":{"x-litellm-attempted-fallbacks":0}}"#,
    "alias"
)]
#[case::fastest(r#"{"fastest_response_batch_completion":true}"#, "provider")]
#[case::winner(
    r#"{"fastest_response_batch_completion":true,"additional_headers":{"x-litellm-model-group":"winner"}}"#,
    "winner"
)]
#[case::selected(r#"{"azure_model_router_selected_model":"provider"}"#, "provider")]
#[tokio::test]
async fn completed_model_from_hidden_params(#[case] hidden: &str, #[case] expected: &str) {
    let mut result: InteractionsApiResponse =
        serde_json::from_str(r#"{"model":"provider"}"#).unwrap();
    result.hidden_params = serde_json::from_str(hidden).unwrap();
    let data = JsonObject::new();
    let model = Some(("alias", &data));
    let answer = Answer::json(&result, &result.hidden_params, model).unwrap();
    let bytes = to_bytes(answer.response.into_body(), 0x0001_0000)
        .await
        .unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["model"], expected);
    assert!(body.get("_hidden_params").is_none());
}

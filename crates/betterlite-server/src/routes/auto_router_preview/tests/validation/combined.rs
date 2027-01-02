#![cfg(test)]

use super::super::{ADMIN, Json, empty_config, http::post_body, object, rstest, state_for};

const MESSAGE: (&str, &str) = ("messages", "value_error");
const CONFIG: (&str, &str) = ("complexity_router_config", "value_error");
const MISSING: (&str, &str) = ("complexity_router_config", "missing");
const ID: (&str, &str) = ("saved_model_id", "string_too_short");

#[rstest]
#[case::empty_id(r#"{"prompt":"q","complexity_router_config":{"classifier_type":"llm"},"saved_model_id":""}"#, &[CONFIG, ID])]
#[case::blank_carrier(r#"{"prompt":" ","complexity_router_config":{"classifier_type":"llm"},"saved_model_id":""}"#, &[CONFIG, ID])]
#[case::both(r#"{"prompt":"q","messages":[{"role":""}],"complexity_router_config":{"classifier_type":"llm"},"saved_model_id":""}"#, &[MESSAGE, CONFIG, ID])]
#[case::content(r#"{"messages":[{"role":"a","content":{}}],"complexity_router_config":{},"saved_model_id":""}"#, &[MESSAGE, ID])]
#[case::policy(r#"{"messages":[{}],"complexity_router_config":{"classifier_type":"llm_v2","classifier_llm_config":{"model":"j"},"llm_v2_config":{"efficient_profile":"a","capable_profile":"b","harness":"t","max_quality_gap":0}},"saved_model_id":""}"#, &[MESSAGE, CONFIG, ID])]
#[case::missing(r#"{"messages":[{}],"saved_model_id":""}"#, &[MESSAGE, MISSING, ID])]
#[case::missing_only(r#"{"prompt":"q"}"#, &[MISSING])]
#[case::missing_saved(r#"{"saved_model_id":"saved"}"#, &[MISSING])]
#[case::missing_messages(r#"{"messages":[{}]}"#, &[MESSAGE, MISSING])]
#[case::missing_id(r#"{"saved_model_id":""}"#, &[MISSING, ID])]
#[tokio::test]
async fn auto_router_preview_boundaries(#[case] body: &str, #[case] expected: &[(&str, &str)]) {
    let state = state_for(&empty_config());
    let (status, result) = post_body(&state, ADMIN, body.to_owned()).await;
    assert_eq!(status, 422);
    let Json::List(issues) = &result["detail"] else {
        panic!("missing validation issues");
    };
    let actual: Vec<_> = issues
        .iter()
        .map(|issue| {
            let detail = object(Some(issue)).unwrap();
            (detail["type"].clone(), detail["loc"].clone())
        })
        .collect();
    let wanted: Vec<_> = expected
        .iter()
        .map(|&(field, kind)| {
            let loc = vec![Json::Text("body".to_owned()), Json::Text(field.to_owned())];
            (Json::Text(kind.to_owned()), Json::List(loc))
        })
        .collect();
    assert_eq!(actual, wanted);
}

#![cfg(test)]

use super::super::{ADMIN, Json, empty_config, http::post_body, object, rstest, state_for};

#[rstest]
#[case::empty_id(r#""prompt":"q""#, r#"{"classifier_type":"llm"}"#, &["complexity_router_config", "saved_model_id"])]
#[case::blank_carrier(r#""prompt":" ""#, r#"{"classifier_type":"llm"}"#, &["complexity_router_config", "saved_model_id"])]
#[case::both(r#""prompt":"q","messages":[{"role":""}]"#, r#"{"classifier_type":"llm"}"#, &["messages", "complexity_router_config", "saved_model_id"])]
#[case::content(r#""messages":[{"role":"a","content":{}}]"#, "{}", &["messages", "saved_model_id"])]
#[case::policy(r#""messages":[{}]"#, r#"{"classifier_type":"llm_v2","classifier_llm_config":{"model":"j"},"llm_v2_config":{"efficient_profile":"a","capable_profile":"b","harness":"t","max_quality_gap":0}}"#, &["messages","complexity_router_config","saved_model_id"])]
#[tokio::test]
async fn auto_router_preview_boundaries(
    #[case] carrier: &str,
    #[case] config: &str,
    #[case] expected: &[&str],
) {
    let state = state_for(&empty_config());
    let body = format!(r#"{{"saved_model_id":"","complexity_router_config":{config},{carrier}}}"#);
    let (status, result) = post_body(&state, ADMIN, body).await;
    assert_eq!(status, 422);
    let Json::List(issues) = &result["detail"] else {
        panic!("missing validation issues");
    };
    assert_eq!(issues.len(), expected.len());
    let actual: Vec<_> = issues
        .iter()
        .map(|issue| {
            let detail = object(Some(issue)).unwrap();
            (detail["type"].clone(), detail["loc"].clone())
        })
        .collect();
    let wanted: Vec<_> = expected
        .iter()
        .map(|&field| {
            let kind = if field == "saved_model_id" {
                "string_too_short"
            } else {
                "value_error"
            };
            let loc = vec![Json::Text("body".to_owned()), Json::Text(field.to_owned())];
            (Json::Text(kind.to_owned()), Json::List(loc))
        })
        .collect();
    assert_eq!(actual, wanted);
}

#![cfg(test)]

use super::{Detail, StatusCode, call, rstest};

const JEV: &str =
    r#"{"classifier_type":"jev","jev_classifier_config":{"deployment_name":"allowed"}}"#;

#[rstest]
#[case::plugin(r#"{"plugins":[]}"#, 1, false, 422)]
#[case::classifier_plugin(r#"{"classifier_plugin":{}}"#, 1, false, 422)]
#[case::limited(
    r#"{"semantic_keyword_matching":true,"embedding_model":"allowed"}"#,
    1,
    true,
    200
)]
#[case::free(
    r#"{"tiers":{"SIMPLE":"x"},"context_compaction":{"model":"x"}}"#,
    1,
    false,
    200
)]
#[case::embedding(
    r#"{"semantic_keyword_matching":true,"embedding_model":"x"}"#,
    1,
    true,
    403
)]
#[case::llm(
    r#"{"classifier_type":"llm","classifier_llm_config":{"model":"x"}}"#,
    1,
    false,
    403
)]
#[case::throttled(JEV, 1, true, 400)]
#[case::evaluation(r#"{"classifier_type":"jev"}"#, 1, true, 403)]
#[case::over(
    r#"{"classifier_type":"llm","classifier_llm_config":{"model":"allowed"}}"#,
    1,
    false,
    400
)]
#[case::under_budget(JEV, 0, false, 200)]
#[tokio::test]
async fn router_preview_validation_boundaries(
    #[case] text: &str,
    #[case] spend: u32,
    #[case] throttle: bool,
    #[case] status: u16,
) {
    let result = Box::pin(call(text, spend, throttle)).await;
    if status == 200 {
        result.unwrap();
        return;
    }
    let rejection = result.unwrap_err().rejection();
    assert_eq!(rejection.status.as_u16(), status);
    if rejection.status == StatusCode::BAD_REQUEST {
        let Detail::Proxy(error) = rejection.detail else {
            panic!("missing proxy error")
        };
        assert_eq!(error.error_type, "budget_exceeded");
        assert_eq!(error.code, "400");
        assert_eq!(error.param, None);
        assert_eq!(
            error.message.contains("JEV Test Routing"),
            text.contains("jev")
        );
    }
}

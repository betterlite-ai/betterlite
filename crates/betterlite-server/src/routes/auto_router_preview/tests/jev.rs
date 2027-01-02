#![cfg(test)]

use super::{ADMIN, Json, Ordering, empty_config, object, register, rstest, send, state_for};

#[rstest]
#[case::missing_key("{}", 400)]
#[case::inline_destination(r#"{"api_base":"https://untrusted.invalid","api_key":"fixture"}"#, 422)]
#[tokio::test]
async fn auto_router_preview_boundaries(#[case] connection: &str, #[case] expected: u16) {
    let state = state_for(&empty_config());
    let judge = register(&state, false).await;
    let config = format!(
        r#"{{"classifier_type":"jev","jev_classifier_config":{connection},"tiers":{{"SIMPLE":"small","MEDIUM":"large"}}}}"#
    );
    let (status, response) = send(&state, ADMIN, &config).await;
    assert_eq!(status, expected);
    assert_eq!(judge.calls.load(Ordering::Relaxed), 0);
    if status == 400 {
        let detail = object(response.get("detail")).unwrap();
        let message = "Could not route this prompt: jev_classifier_config.api_key or TYPESAFE_API_KEY is required for classifier_type 'jev'";
        assert_eq!(detail["error"], Json::Text(message.to_owned()));
    } else {
        let issues: Json = serde_json::from_str(r#"[{"type":"value_error","loc":["body","complexity_router_config","jev_classifier_config","api_base"],"msg":"Invalid classifier settings"}]"#).unwrap();
        assert_eq!(response["detail"], issues);
    }
}

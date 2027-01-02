#![cfg(test)]

use super::super::{
    ADMIN, Json, Ordering, empty_config, http::post_body, object, register, rstest, state_for,
};

#[rstest]
#[case::absent("", "", 400)]
#[case::router(r#","default_model":"large""#, "", 200)]
#[case::deployment("", r#","default_model":"large""#, 200)]
#[case::both(r#","default_model":"fast""#, r#","default_model":"large""#, 200)]
#[tokio::test]
async fn auto_router_preview_boundaries(
    #[case] router: &str,
    #[case] deployment: &str,
    #[case] expected: u16,
) {
    let state = state_for(&empty_config());
    let judge = register(&state, false).await;
    let body = format!(
        r#"{{"prompt":"hello","complexity_router_config":{{"classifier_fallback":"default_model","tiers":{{"MEDIUM":"small"}}{router}}}{deployment}}}"#
    );
    let (status, response) = post_body(&state, ADMIN, body).await;
    assert_eq!(status, expected, "{response:?}");
    assert_eq!(judge.calls.load(Ordering::Relaxed), 0);
    if expected == 400 {
        let detail = object(response.get("detail")).unwrap();
        let message = "Could not route this prompt: classifier_fallback='default_model' requires a default model";
        assert_eq!(detail["error"], Json::Text(message.to_owned()));
    } else {
        assert_eq!(response["routed_model"], Json::Text("large".to_owned()));
        let decision = object(response.get("routing_decision")).unwrap();
        assert_eq!(decision["tier"], Json::Text("SIMPLE".to_owned()));
    }
}

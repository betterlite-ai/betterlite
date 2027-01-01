#![cfg(test)]
use super::{Json, bad, empty_config, rstest, send, state_for};
#[rstest]
#[case::ttl(bad::TTL)]
#[case::minimum(bad::LOW)]
#[case::maximum(bad::HIGH)]
#[case::cooldown(bad::COOLDOWN)]
#[case::keyword(bad::KEYWORD)]
#[case::empty(bad::EMPTY)]
#[case::buffer(bad::BUFFER)]
#[case::required(bad::REQUIRED)]
#[case::gap(bad::GAP)]
#[case::missing_tier(bad::TIER)]
#[case::negative_step(bad::STEP)]
#[case::zero_output(bad::TOKENS)]
#[tokio::test]
async fn auto_router_preview_boundaries(#[case] input: bad::Case) {
    let (config, kind, path) = input;
    let state = state_for(&empty_config());
    let user = r#"{"user_role":"internal_user"}"#;
    let (status, body) = send(&state, user, config).await;
    assert_eq!(status, 422);
    let Json::List(issues) = &body["detail"] else {
        panic!("expected validation issues")
    };
    let issue = super::object(issues.first()).unwrap();
    let loc = format!(r#"["body","complexity_router_config",{path}]"#);
    assert_eq!(issue["loc"], serde_json::from_str::<Json>(&loc).unwrap());
    assert_eq!(issue["type"], Json::Text(kind.to_owned()));
    let saved = format!(r#"{config},"saved_model_id":"missing""#);
    assert_eq!(send(&state, user, &saved).await, (status, body));
}

#![cfg(test)]
use super::{Json, bad, empty_config, rstest, send, state_for};
#[rstest]
#[case::sections(bad::SECTIONS)]
#[case::version_length(bad::LONG)]
#[case::v2_fields(bad::V2_FIELDS)]
#[case::mixed(bad::MIXED)]
#[case::literal_keys(bad::KEYS)]
#[case::empty_version(bad::VERSION)]
#[case::version_pattern(bad::PATTERN)]
#[case::threshold_range(bad::RANGE)]
#[case::v2_calibration(bad::CALIBRATION)]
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
#[case::duplicate(bad::DUPLICATE)]
#[case::extra(bad::EXTRA)]
#[case::slope_low(bad::SLOPE_LOW)]
#[case::slope_high(bad::SLOPE_HIGH)]
#[case::intercept_low(bad::INTERCEPT_LOW)]
#[case::intercept_high(bad::INTERCEPT_HIGH)]
#[case::heuristic_low(bad::HEURISTIC_LOW)]
#[case::heuristic_high(bad::HEURISTIC_HIGH)]
#[case::hybrid_low(bad::HYBRID_LOW)]
#[case::hybrid_high(bad::HYBRID_HIGH)]
#[case::indexed_rules(bad::INDEXED_RULES)]
#[case::independent_sections(bad::INDEPENDENT_SECTIONS)]
#[tokio::test]
async fn auto_router_preview_boundaries(#[case] input: bad::Case) {
    let (config, expected) = input;
    let state = state_for(&empty_config());
    let user = r#"{"user_role":"internal_user"}"#;
    let (status, body) = send(&state, user, config).await;
    assert_eq!(status, 422);
    let issues: Json = serde_json::from_str(expected).unwrap();
    assert_eq!(body["detail"], issues);
    let saved = format!(r#"{config},"saved_model_id":"missing""#);
    assert_eq!(send(&state, user, &saved).await, (status, body));
}

mod combined;
mod fallback;

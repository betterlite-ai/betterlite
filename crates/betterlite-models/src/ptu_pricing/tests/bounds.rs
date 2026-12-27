use rstest::rstest;

use super::model_info;
use crate::ptu_pricing::{PtuModelInfo, ptu_bounds_error};

const COUNT_BOUND: &str = "ptu_count must be a positive integer no greater than 1000000";
const RATE_BOUND: &str = "cost_per_ptu_per_hour must be a finite number between 0 and 1000000.0";
const WINDOW: &str = "ptu_effective_to must be after ptu_effective_from";

fn bounds_error(source: &str) -> Option<String> {
    let info = model_info(source);
    ptu_bounds_error(&PtuModelInfo::from(&info))
}

#[rstest]
#[case::count_zero(r#"{"ptu_count":0,"cost_per_ptu_per_hour":3.5}"#, Some(COUNT_BOUND))]
#[case::count_negative(r#"{"ptu_count":-1,"cost_per_ptu_per_hour":3.5}"#, Some(COUNT_BOUND))]
#[case::count_past_the_cap(r#"{"ptu_count":1000001}"#, Some(COUNT_BOUND))]
#[case::count_negative_text(r#"{"ptu_count":"-1"}"#, Some(COUNT_BOUND))]
#[case::count_at_the_cap(r#"{"ptu_count":1000000}"#, None)]
#[case::count_of_one(r#"{"ptu_count":1}"#, None)]
#[case::rate_negative(r#"{"ptu_count":2,"cost_per_ptu_per_hour":-1}"#, Some(RATE_BOUND))]
#[case::rate_past_the_cap(r#"{"cost_per_ptu_per_hour":1000001}"#, Some(RATE_BOUND))]
#[case::rate_just_past_the_cap(r#"{"cost_per_ptu_per_hour":1000000.5}"#, Some(RATE_BOUND))]
#[case::rate_at_the_cap(r#"{"cost_per_ptu_per_hour":1000000}"#, None)]
#[case::rate_zero(r#"{"cost_per_ptu_per_hour":0}"#, None)]
#[case::inverted_window(
    r#"{"ptu_effective_from":"2026-02-01T00:00:00Z","ptu_effective_to":"2026-01-01T00:00:00Z"}"#,
    Some(WINDOW)
)]
#[case::empty_window(
    r#"{"ptu_effective_from":"2026-01-01T00:00:00Z","ptu_effective_to":"2026-01-01T00:00:00Z"}"#,
    Some(WINDOW)
)]
#[case::end_without_a_start(r#"{"ptu_effective_to":"2026-01-01T00:00:00Z"}"#, None)]
#[case::count_with_a_fraction(r#"{"ptu_count":2.5}"#, Some("ptu_count must be an integer"))]
#[case::count_not_a_number(r#"{"ptu_count":"two"}"#, Some("ptu_count must be an integer"))]
#[case::count_a_boolean(r#"{"ptu_count":true}"#, Some("ptu_count must be an integer"))]
#[case::rate_not_a_number(
    r#"{"cost_per_ptu_per_hour":"cheap"}"#,
    Some("cost_per_ptu_per_hour must be a number")
)]
#[case::start_not_a_datetime(
    r#"{"ptu_effective_from":"soon"}"#,
    Some("ptu_effective_from must be a datetime")
)]
#[case::end_not_a_datetime(
    r#"{"ptu_effective_from":"2026-01-01T00:00:00Z","ptu_effective_to":7}"#,
    Some("ptu_effective_to must be a datetime")
)]
#[case::whole_float_count(r#"{"ptu_count":2.0,"cost_per_ptu_per_hour":3.5}"#, None)]
#[case::count_as_text(r#"{"ptu_count":"2","cost_per_ptu_per_hour":"3.5"}"#, None)]
#[case::null_fields(
    r#"{"ptu_count":null,"cost_per_ptu_per_hour":null,"ptu_effective_from":null,"ptu_effective_to":null}"#,
    None
)]
#[case::no_ptu_fields(r#"{"team_id":"team-a"}"#, None)]
#[case::valid_row(
    r#"{"ptu_count":2,"cost_per_ptu_per_hour":3.5,"ptu_effective_from":"2026-01-01T00:00:00Z","ptu_effective_to":"2026-02-01T00:00:00Z"}"#,
    None
)]
fn model_info_bounds_follow_the_model_info_validator(
    #[case] source: &str,
    #[case] expected: Option<&str>,
) {
    assert_eq!(bounds_error(source).as_deref(), expected);
}

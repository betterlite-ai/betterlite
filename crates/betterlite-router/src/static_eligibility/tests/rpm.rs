use betterlite_models::decisions::Json;
use rstest::rstest;
use serde_json::Number;

use super::support::{ids, spec, with_param};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::static_eligibility::error::EligibilityError;
use crate::static_eligibility::filter::Cause;
use crate::static_eligibility::rpm::{RateLimited, RpmCounts, RpmUsage, filter_rpm};

fn limited(id: &str, rpm: Option<Json>) -> DeploymentSpec {
    let deployment = spec("gpt", id, "openai/gpt-4o", "");
    match rpm {
        Some(value) => with_param(deployment, "rpm", value),
        None => deployment,
    }
}

fn integer(value: i64) -> Json {
    Json::Number(Number::from(value))
}

fn counts(local: i64, window: i64) -> RpmUsage {
    RpmUsage::Counted(RpmCounts { local, window })
}

fn float(value: f64) -> Option<Json> {
    Number::from_f64(value).map(Json::Number)
}

fn kept(rpm: Option<Json>, used: RpmUsage) -> bool {
    let mut causes = Vec::new();
    let result = filter_rpm(vec![limited("a", rpm)], |_| used, &mut causes);
    assert_eq!(result.limited, result.deployments.is_empty());
    assert_eq!(causes.len(), usize::from(result.deployments.is_empty()));
    !result.deployments.is_empty()
}

#[rstest]
#[case::local_under(Some(integer(3)), counts(2, 0), true)]
#[case::local_at(Some(integer(3)), counts(3, 0), false)]
#[case::local_over(Some(integer(3)), counts(4, 0), false)]
#[case::window_under(Some(integer(3)), counts(0, 2), true)]
#[case::window_at(Some(integer(3)), counts(0, 3), false)]
#[case::window_over(Some(integer(3)), counts(0, 9), false)]
#[case::larger_is_the_window(Some(integer(5)), counts(1, 5), false)]
#[case::larger_is_the_local(Some(integer(5)), counts(5, 1), false)]
#[case::both_under(Some(integer(5)), counts(4, 4), true)]
#[case::zero_rpm_with_no_usage(Some(integer(0)), counts(0, 0), false)]
#[case::negative_rpm(Some(integer(-1)), counts(0, 0), false)]
#[case::no_rpm(None, counts(100, 100), true)]
#[case::null_rpm(Some(Json::Null), counts(100, 100), true)]
#[case::float_rpm_is_ignored(float(1.0), counts(100, 100), true)]
#[case::string_rpm_is_ignored(Some(Json::Text("1".to_owned())), counts(100, 100), true)]
#[case::true_is_one_at_one(Some(Json::Bool(true)), counts(1, 0), false)]
#[case::true_is_one_under(Some(Json::Bool(true)), counts(0, 0), true)]
#[case::false_is_zero(Some(Json::Bool(false)), counts(0, 0), false)]
#[case::beyond_i64_is_never_reached(
    Some(Json::Number(Number::from(u64::MAX))),
    counts(i64::MAX, i64::MAX),
    true
)]
#[case::skipped_strategy_keeps_a_deployment_at_its_limit(Some(integer(1)), RpmUsage::Skipped, true)]
fn rpm_check_keeps_or_drops(
    #[case] rpm: Option<Json>,
    #[case] used: RpmUsage,
    #[case] expected: bool,
) {
    assert_eq!(kept(rpm, used), expected);
}

#[test]
fn rpm_check_reads_the_counts_of_each_deployment_id() {
    let pool = vec![
        limited("full", Some(integer(2))),
        limited("free", Some(integer(2))),
        limited("unlimited", None),
    ];
    let mut causes = Vec::new();
    let result = filter_rpm(
        pool,
        |id| counts(if id == "full" { 2 } else { 1 }, 0),
        &mut causes,
    );
    assert_eq!(ids(&result.deployments), ["free", "unlimited"]);
    assert!(result.limited);
    assert_eq!(
        causes,
        [Cause::RateLimit {
            model_name: "gpt".to_owned()
        }]
    );
}

#[test]
fn rpm_check_leaves_an_untouched_pool_not_limited() {
    let mut causes = Vec::new();
    let result = filter_rpm(
        vec![limited("a", Some(integer(9)))],
        |_| counts(1, 1),
        &mut causes,
    );
    assert!(!result.limited);
    assert!(causes.is_empty());
}

#[test]
fn the_rate_limit_error_carries_litellms_message() {
    let error = EligibilityError::from(RateLimited {
        model: "gpt".to_owned(),
    });
    assert_eq!(
        error.to_string(),
        "No deployments available for selected model."
    );
}

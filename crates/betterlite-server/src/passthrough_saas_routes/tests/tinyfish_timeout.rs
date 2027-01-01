use axum::http::StatusCode;
use betterlite_config::sections::passthrough_request_policies::Settings as PassThroughTimeoutSettings;
use betterlite_models::passthrough_policies::generic_timeout::DEFAULT_TIMEOUT_SECONDS;
use rstest::rstest;

use super::support::{TestDeps, call, request};
use crate::pass_through_logging::tinyfish::TINYFISH_TIMEOUT_SECONDS;
use crate::passthrough_saas_routes::tinyfish::tinyfish_timeout;

fn timeout(seconds: f64) -> PassThroughTimeoutSettings {
    PassThroughTimeoutSettings {
        request_timeout: seconds,
        bedrock_agent_runtime_disabled: false,
    }
}

#[test]
fn an_unset_timeout_gets_the_run_allowance() {
    assert_eq!(
        tinyfish_timeout(PassThroughTimeoutSettings::default()).map(f64::to_bits),
        Some(TINYFISH_TIMEOUT_SECONDS.to_bits())
    );
    assert_eq!(
        tinyfish_timeout(timeout(DEFAULT_TIMEOUT_SECONDS)).map(f64::to_bits),
        Some(TINYFISH_TIMEOUT_SECONDS.to_bits())
    );
}

#[rstest]
#[case::a_short_timeout(30.0_f64)]
#[case::zero(0.0_f64)]
#[case::one_second(1.0_f64)]
#[case::just_above_the_default(600.001_f64)]
fn an_operator_timeout_is_left_alone(#[case] seconds: f64) {
    assert_eq!(tinyfish_timeout(timeout(seconds)), None);
}

#[tokio::test]
async fn the_route_records_the_run_allowance_by_default() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run",
            Some("application/json"),
            b"{}",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        deps.routes.calls()[0].timeout.map(f64::to_bits),
        Some(TINYFISH_TIMEOUT_SECONDS.to_bits())
    );
}

#[tokio::test]
async fn the_route_leaves_a_configured_timeout_unset() {
    let deps = TestDeps::default().with_request_timeout(30.0_f64);
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/tinyfish/v1/automation/run",
            Some("application/json"),
            b"{}",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].timeout, None);
}

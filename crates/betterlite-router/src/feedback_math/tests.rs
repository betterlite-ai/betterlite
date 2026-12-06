#![cfg(test)]

use rstest::rstest;

use super::{BanditDeltaValues, FeedbackMathError, compute_bandit_delta};
use crate::feedback_signals::signal::SignalDelta;

fn signal_with<Configure>(configure: Configure) -> SignalDelta
where
    Configure: FnOnce(&mut SignalDelta),
{
    let mut delta = SignalDelta::default();
    configure(&mut delta);
    delta
}

#[rstest]
#[case::satisfaction(signal_with(|delta| delta.satisfaction = 1), 1.0_f64, 0.0_f64)]
#[case::misalignment(signal_with(|delta| delta.misalignment = 1), 0.0_f64, 1.0_f64)]
#[case::stagnation(signal_with(|delta| delta.stagnation = 1), 0.0_f64, 1.0_f64)]
#[case::disengagement(signal_with(|delta| delta.disengagement = 1), 0.0_f64, 1.0_f64)]
#[case::failure(signal_with(|delta| delta.failure = 1), 0.0_f64, 1.0_f64)]
#[case::loop_signal(signal_with(|delta| delta.r#loop = 1), 0.0_f64, 0.5_f64)]
#[case::three_loops(signal_with(|delta| delta.r#loop = 3), 0.0_f64, 1.5_f64)]
#[case::exhaustion_ignored(signal_with(|delta| delta.exhaustion = 4), 0.0_f64, 0.0_f64)]
#[case::every_negative(
    signal_with(|delta| {
        delta.misalignment = 1;
        delta.stagnation = 1;
        delta.disengagement = 1;
        delta.failure = 2;
        delta.r#loop = 2;
        delta.exhaustion = 1;
    }),
    0.0_f64,
    6.0_f64
)]
#[case::both_sides(
    signal_with(|delta| {
        delta.satisfaction = 2;
        delta.failure = 1;
    }),
    2.0_f64,
    1.0_f64
)]
#[case::nothing_fired(signal_with(|_delta| {}), 0.0_f64, 0.0_f64)]
fn maps_each_signal_to_the_pinned_posterior_side(
    #[case] delta: SignalDelta,
    #[case] alpha: f64,
    #[case] beta: f64,
) {
    let values = compute_bandit_delta(&delta).unwrap();
    assert_eq!(values.alpha.to_bits(), alpha.to_bits());
    assert_eq!(values.beta.to_bits(), beta.to_bits());
}

#[test]
fn empty_delta_is_zero() {
    let values = compute_bandit_delta(&SignalDelta::default()).unwrap();
    assert!(values.is_zero());
    assert!(!BanditDeltaValues::new(1.0, 0.0).unwrap().is_zero());
    assert!(!BanditDeltaValues::new(0.0, 1.0).unwrap().is_zero());
}

#[test]
fn non_finite_values_are_rejected() {
    assert!(matches!(
        BanditDeltaValues::new(f64::NAN, 0.0),
        Err(FeedbackMathError::NonFinite { field: "alpha", .. })
    ));
    assert!(matches!(
        BanditDeltaValues::new(0.0, f64::INFINITY),
        Err(FeedbackMathError::NonFinite { field: "beta", .. })
    ));
    assert!(matches!(
        BanditDeltaValues::new(0.0, f64::NEG_INFINITY),
        Err(FeedbackMathError::NonFinite { field: "beta", .. })
    ));
}

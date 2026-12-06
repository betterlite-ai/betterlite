#![expect(
    clippy::float_arithmetic,
    reason = "pinned statistical routing arithmetic"
)]

mod tests;

use std::cmp::Ordering;

use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use thiserror::Error;

use crate::feedback_signals::signal::SignalDelta;

const LOOP_WEIGHT: f64 = 0.5;
const ZERO: f64 = 0.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BanditDeltaValues {
    pub alpha: f64,
    pub beta: f64,
}

impl BanditDeltaValues {
    pub fn new(alpha: f64, beta: f64) -> Result<Self, FeedbackMathError> {
        if !alpha.is_finite() {
            return Err(FeedbackMathError::NonFinite {
                field: "alpha",
                value: alpha,
            });
        }
        if !beta.is_finite() {
            return Err(FeedbackMathError::NonFinite {
                field: "beta",
                value: beta,
            });
        }
        Ok(Self { alpha, beta })
    }

    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.alpha.total_cmp(&ZERO) == Ordering::Equal
            && self.beta.total_cmp(&ZERO) == Ordering::Equal
    }
}

#[derive(Debug, Error, PartialEq)]
pub enum FeedbackMathError {
    #[error("the adaptive feedback cannot use a non-finite {field} value, got {value}")]
    NonFinite { field: &'static str, value: f64 },
}

// the v0 mapping is pinned: satisfaction moves alpha, every other negative signal moves beta, and exhaustion stays out of the posterior
pub fn compute_bandit_delta(delta: &SignalDelta) -> Result<BanditDeltaValues, FeedbackMathError> {
    let alpha = count_to_f64(delta.satisfaction);
    let failures = delta
        .misalignment
        .saturating_add(delta.stagnation)
        .saturating_add(delta.disengagement)
        .saturating_add(delta.failure);
    let beta = count_to_f64(failures) + LOOP_WEIGHT * count_to_f64(delta.r#loop);
    BanditDeltaValues::new(alpha, beta)
}

fn count_to_f64(count: i64) -> f64 {
    Decimal::from(count).to_f64().unwrap_or(f64::NAN)
}

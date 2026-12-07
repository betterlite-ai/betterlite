#![expect(
    clippy::float_arithmetic,
    reason = "pinned statistical routing arithmetic"
)]

const MIN_PROBABILITY: f64 = 1e-6;

// LLMV2ProbabilityCalibration.calibrate: the pinned logit, clipped away from both ends
pub(crate) fn calibrate(slope: f64, intercept: f64, probability: f64) -> f64 {
    let clipped = probability.clamp(MIN_PROBABILITY, 1.0_f64 - MIN_PROBABILITY);
    let scaled = slope * (clipped / (1.0_f64 - clipped)).ln();
    let logit = scaled + intercept;
    if logit >= 0.0_f64 {
        1.0_f64 / (1.0_f64 + (-logit).exp())
    } else {
        let exponential = logit.exp();
        exponential / (1.0_f64 + exponential)
    }
}

// LLMV2Decision.use_efficient: the quality gap is inclusive and carries float_info.epsilon
pub(crate) fn within_quality_gap(efficient: f64, capable: f64, max_quality_gap: f64) -> bool {
    let difference = capable - efficient;
    let allowance = max_quality_gap + f64::EPSILON;
    difference <= allowance
}

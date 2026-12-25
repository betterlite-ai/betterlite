#![expect(
    clippy::float_arithmetic,
    reason = "pinned statistical routing arithmetic"
)]

use crate::bandit_math::BanditCell;
use crate::bandit_math::error::BanditMathError;

// The queue and the loader sum with Python's float arithmetic here, refusing a non-finite input or sum
pub fn accumulate(
    current: BanditCell,
    delta_alpha: f64,
    delta_beta: f64,
) -> Result<BanditCell, BanditMathError> {
    let alpha = current.alpha + delta_alpha;
    let beta = current.beta + delta_beta;
    BanditCell::new(alpha, beta)
}

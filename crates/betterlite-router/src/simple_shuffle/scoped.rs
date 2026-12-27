use std::ops::{Div as _, Mul as _};

use betterlite_config::sections::router_weights::Group;
use num_traits::ToPrimitive as _;
use rand::{Rng, RngExt as _};

use crate::simple_shuffle::error::ShuffleError;
use crate::simple_shuffle::{Candidate, pick};

// _scoped_weights before weight, rpm and tpm: an id the group does not name weighs 0, and the shares are normalized by the largest
pub fn select<R>(
    eligible: &[(&str, Candidate)],
    group: &Group,
    random: &mut R,
) -> Result<usize, ShuffleError>
where
    R: Rng,
{
    let mut candidates: Vec<_> = eligible.iter().map(|(_, candidate)| *candidate).collect();
    let mut weights: Vec<_> = eligible
        .iter()
        .map(|(id, _)| group.get(*id).copied().unwrap_or_default())
        .collect();
    let largest = weights.iter().copied().fold(0.0_f64, f64::max);
    if largest > 0.0_f64 {
        for weight in &mut weights {
            *weight = (*weight).div(largest);
        }
        // A shared random offset rounds fractional shares without permanently excluding tiny weights.
        let scale = 2_147_483_648.0_f64.div(weights.iter().sum::<f64>());
        let fractional = weights
            .iter()
            .any(|weight| weight.mul(scale).fract().is_normal());
        let mut offset = if fractional {
            random.random::<f64>()
        } else {
            0.0_f64
        };
        for (candidate, weight) in candidates.iter_mut().zip(weights) {
            let count = weight.mul_add(scale, offset);
            candidate.weight = count.to_u32().unwrap_or_default();
            offset = count.fract();
        }
    }
    pick(&candidates, random)
}

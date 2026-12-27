mod tests;
use super::punycode_digit;
use std::ops::Range;
const BASE: u128 = 35_u128;
const SCALE: u128 = 9_321_739_789_445_371_744_632_720_947_265_625_u128;
const UPPER: u128 = 326_260_892_630_588_011_062_145_233_154_296_875_u128;
const LIMB: u128 = 0x0001_0000_0000_0000_0000_u128;
const EXACT_LIMIT: usize = 512_usize;
#[derive(Clone, Copy)]
pub(super) struct Sci35 {
    mantissa: u128,
    exponent: i64,
}
impl Sci35 {
    pub(super) const ZERO: Self = Self {
        mantissa: 0_u128,
        exponent: 0_i64,
    };
    pub(super) const ONE: Self = Self {
        mantissa: SCALE,
        exponent: 0_i64,
    };
    const fn normalized(mut mantissa: u128, mut exponent: i64) -> Self {
        if mantissa == 0_u128 {
            return Self::ZERO;
        }
        while mantissa >= UPPER || mantissa < SCALE {
            if mantissa >= UPPER {
                mantissa = mantissa.div_euclid(BASE);
                exponent = exponent.saturating_add(1_i64);
            } else {
                mantissa = mantissa.saturating_mul(BASE);
                exponent = exponent.saturating_sub(1_i64);
            }
        }
        Self { mantissa, exponent }
    }
    pub(super) const fn mul_small(self, factor: u128) -> Self {
        if self.mantissa == 0_u128 || factor == 0_u128 {
            return Self::ZERO;
        }
        Self::normalized(self.mantissa.saturating_mul(factor), self.exponent)
    }
    pub(super) const fn plus(self, other: Self) -> Self {
        if self.mantissa == 0_u128 || other.mantissa == 0_u128 {
            return if self.mantissa == 0_u128 { other } else { self };
        }
        let (larger, smaller) = if self.exponent >= other.exponent {
            (self, other)
        } else {
            (other, self)
        };
        let steps = larger.exponent.saturating_sub(smaller.exponent);
        let contribution = if steps >= 24_i64 {
            0_u128
        } else {
            let mut folded = smaller.mantissa;
            let mut rounds = 0_i64;
            while rounds < steps {
                folded = folded.div_euclid(BASE);
                rounds = rounds.saturating_add(1_i64);
            }
            folded
        };
        Self::normalized(
            larger.mantissa.saturating_add(contribution),
            larger.exponent,
        )
    }
    const fn floor_div(self, denominator: u128) -> Self {
        if self.mantissa == 0_u128 || denominator == 0_u128 {
            return Self::ZERO;
        }
        Self::normalized(self.mantissa.div_euclid(denominator), self.exponent)
    }
    pub(super) fn adapt_bias(self, first: bool, modulus: u128) -> u32 {
        let divisor = if first { 700_u128 } else { 2_u128 };
        let quotient = self.floor_div(divisor);
        let scaled = quotient.plus(quotient.floor_div(modulus));
        if scaled.mantissa == 0_u128 {
            return 0_u32;
        }
        let two_digits = scaled.mantissa.saturating_mul(BASE).div_euclid(SCALE);
        let (divisions, leading) = if scaled.exponent >= 1_i64 {
            if two_digits <= 455_u128 {
                (scaled.exponent.saturating_sub(1_i64), two_digits)
            } else {
                (scaled.exponent, scaled.mantissa.div_euclid(SCALE))
            }
        } else if scaled.exponent == 0_i64 {
            (0_i64, scaled.mantissa.div_euclid(SCALE))
        } else {
            (0_i64, 0_u128)
        };
        let denominator = leading.saturating_add(38_u128);
        let tail = leading.saturating_mul(36_u128).div_euclid(denominator);
        let count = u128::try_from(divisions).unwrap_or_default();
        let bias = count.saturating_mul(36_u128).saturating_add(tail);
        u32::try_from(bias).unwrap_or(u32::MAX)
    }
}
#[derive(Clone)]
struct Big {
    limbs: Vec<u64>,
}
impl Big {
    fn mul_add(&mut self, factor: u128, add: u128) -> Option<()> {
        let mut carry = add;
        for limb in &mut self.limbs {
            let value = u128::from(*limb).checked_mul(factor)?.checked_add(carry)?;
            *limb = u64::try_from(value.rem_euclid(LIMB)).ok()?;
            carry = value.div_euclid(LIMB);
        }
        while carry > 0_u128 {
            self.limbs.push(u64::try_from(carry.rem_euclid(LIMB)).ok()?);
            carry = carry.div_euclid(LIMB);
        }
        Some(())
    }
    fn div_small(&mut self, divisor: u128) -> Option<()> {
        let mut remainder = 0_u128;
        for limb in self.limbs.iter_mut().rev() {
            let value = remainder
                .checked_mul(LIMB)?
                .checked_add(u128::from(*limb))?;
            *limb = u64::try_from(value.div_euclid(divisor)).ok()?;
            remainder = value.rem_euclid(divisor);
        }
        while self.limbs.last() == Some(&0_u64) {
            self.limbs.pop();
        }
        Some(())
    }
    fn add(&mut self, other: &Self) -> Option<()> {
        let (mut index, mut carry) = (0_usize, 0_u128);
        while index < self.limbs.len() || index < other.limbs.len() || carry > 0_u128 {
            let left = self.limbs.get(index).copied().map_or(0_u128, u128::from);
            let right = other.limbs.get(index).copied().map_or(0_u128, u128::from);
            let total = left.checked_add(right)?.checked_add(carry)?;
            let low = u64::try_from(total.rem_euclid(LIMB)).ok()?;
            carry = total.div_euclid(LIMB);
            if let Some(slot) = self.limbs.get_mut(index) {
                *slot = low;
            } else {
                self.limbs.push(low);
            }
            index = index.saturating_add(1_usize);
        }
        Some(())
    }
}
fn reconstruct(extended: &[u8], start: usize, last_index: usize, start_bias: u32) -> Option<Big> {
    let last = u64::try_from(punycode_digit(*extended.get(last_index)?)?).ok()?;
    let mut value = Big {
        limbs: if last == 0_u64 {
            Vec::new()
        } else {
            vec![last]
        },
    };
    let mut index = last_index;
    while index > start {
        index = index.checked_sub(1_usize)?;
        let digit = u128::from(punycode_digit(*extended.get(index)?)?);
        let offset = u128::try_from(index.checked_sub(start)?)
            .ok()?
            .saturating_add(1_u128);
        let cutoff = offset
            .saturating_mul(36_u128)
            .saturating_sub(u128::from(start_bias))
            .clamp(1_u128, 26_u128);
        value.mul_add(36_u128.saturating_sub(cutoff), digit)?;
    }
    Some(value)
}
fn exact_bias(extended: &[u8], span: Range<usize>, start_bias: u32, modulus: u128) -> Option<u32> {
    let last_index = span.end.checked_sub(1_usize)?;
    if last_index < span.start {
        return None;
    }
    let mut value = reconstruct(extended, span.start, last_index, start_bias)?;
    let divisor = if span.start == 0_usize {
        700_u128
    } else {
        2_u128
    };
    value.div_small(divisor)?;
    let mut share = value.clone();
    share.div_small(modulus)?;
    value.add(&share)?;
    let mut divisions = 0_u32;
    while value.limbs.len() > 1_usize
        || value
            .limbs
            .first()
            .copied()
            .is_some_and(|limb| u128::from(limb) > 455_u128)
    {
        value.div_small(35_u128)?;
        divisions = divisions.saturating_add(1_u32);
    }
    let leading = match value.limbs.as_slice() {
        [] => 0_u128,
        [only] => u128::from(*only),
        [_, _, ..] => return None,
    };
    let tail = leading
        .checked_mul(36_u128)?
        .checked_div(leading.checked_add(38_u128)?)?;
    let bias = u128::from(divisions)
        .checked_mul(36_u128)?
        .checked_add(tail)?;
    Some(u32::try_from(bias).unwrap_or(u32::MAX))
}
pub(super) fn overflow_bias(
    extended: &[u8],
    span: Range<usize>,
    start_bias: u32,
    modulus: u128,
    magnitude: Sci35,
) -> u32 {
    let first = span.start == 0_usize;
    if span.end.saturating_sub(span.start) > EXACT_LIMIT {
        return magnitude.adapt_bias(first, modulus);
    }
    exact_bias(extended, span, start_bias, modulus)
        .unwrap_or_else(|| magnitude.adapt_bias(first, modulus))
}

const BASE: u128 = 35_u128;
const SCALE: u128 = 9_321_739_789_445_371_744_632_720_947_265_625_u128;
const UPPER: u128 = 326_260_892_630_588_011_062_145_233_154_296_875_u128;
const TWO_DIGIT_LIMIT: u128 = 455_u128;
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
        while mantissa >= UPPER {
            mantissa = mantissa.div_euclid(BASE);
            exponent = exponent.saturating_add(1_i64);
        }
        while mantissa < SCALE {
            mantissa = mantissa.saturating_mul(BASE);
            exponent = exponent.saturating_sub(1_i64);
        }
        Self { mantissa, exponent }
    }
    pub(super) const fn mul_small(self, factor: u128) -> Self {
        if self.mantissa == 0_u128 || factor == 0_u128 {
            return Self::ZERO;
        }
        let product = self.mantissa.saturating_mul(factor);
        Self::normalized(product, self.exponent)
    }
    pub(super) const fn plus(self, other: Self) -> Self {
        if self.mantissa == 0_u128 {
            return other;
        }
        if other.mantissa == 0_u128 {
            return self;
        }
        let (larger, smaller) = if self.exponent >= other.exponent {
            (self, other)
        } else {
            (other, self)
        };
        let difference = larger.exponent.saturating_sub(smaller.exponent);
        let contribution = if difference >= 24_i64 {
            0_u128
        } else {
            let mut value = smaller.mantissa;
            let mut steps = difference;
            while steps > 0_i64 {
                value = value.div_euclid(BASE);
                steps = steps.saturating_sub(1_i64);
            }
            value
        };
        let total = larger.mantissa.saturating_add(contribution);
        Self::normalized(total, larger.exponent)
    }
    const fn floor_div(self, denominator: u128) -> Self {
        if self.mantissa == 0_u128 || denominator == 0_u128 {
            return Self::ZERO;
        }
        let quotient = self.mantissa.div_euclid(denominator);
        Self::normalized(quotient, self.exponent)
    }
    pub(super) fn adapt_bias(self, first: bool, modulus: u128) -> u32 {
        let divisor = if first { 700_u128 } else { 2_u128 };
        let quotient = self.floor_div(divisor);
        let share = quotient.floor_div(modulus);
        let scaled = quotient.plus(share);
        if scaled.mantissa == 0_u128 {
            return 0_u32;
        }
        let two_digits = scaled.mantissa.saturating_mul(BASE).div_euclid(SCALE);
        let (divisions, leading) = if scaled.exponent >= 1_i64 {
            if two_digits <= TWO_DIGIT_LIMIT {
                (scaled.exponent.saturating_sub(1_i64), two_digits)
            } else {
                (scaled.exponent, scaled.mantissa.div_euclid(SCALE))
            }
        } else if scaled.exponent == 0_i64 {
            (0_i64, scaled.mantissa.div_euclid(SCALE))
        } else {
            (0_i64, 0_u128)
        };
        let tail = leading
            .saturating_mul(36_u128)
            .div_euclid(leading.saturating_add(38_u128));
        let count = if divisions > 0_i64 {
            u128::try_from(divisions).unwrap_or(u128::MAX)
        } else {
            0_u128
        };
        let bias = count.saturating_mul(36_u128).saturating_add(tail);
        u32::try_from(bias).unwrap_or(u32::MAX)
    }
}

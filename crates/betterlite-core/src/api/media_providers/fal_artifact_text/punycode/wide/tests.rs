#![cfg(test)]

use rstest::rstest;

use super::{Sci35, overflow_bias};

#[rstest]
#[case::exact(512_usize, 11_867_u32)]
#[case::bounded(513_usize, 4_u32)]
fn punycode_overflow_long_span_uses_bounded_bias_fallback(
    #[case] length: usize,
    #[case] expected: u32,
) {
    let mut digits = vec![b'9'; length.saturating_sub(1_usize)];
    digits.push(b'a');
    // Force a distinct fallback bias. Exact reconstruction gives 11867 and 11892.
    let magnitude = Sci35::ONE.mul_small(3_500_u128);
    let bias = overflow_bias(&digits, 0..length, 72_u32, 18_u128, magnitude);
    assert_eq!(bias, expected);
}

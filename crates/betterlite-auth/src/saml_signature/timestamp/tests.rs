#![cfg(test)]

use rstest::rstest;

use super::{ALLOWED_CLOCK_DRIFT, parse_saml_time};

#[rstest]
#[case::with_z("2026-01-01T00:00:00Z", 1_767_225_600_i64)]
#[case::without_z("2026-01-01T00:00:00", 1_767_225_600_i64)]
#[case::fraction("2026-01-01T00:00:00.123456Z", 1_767_225_600_i64)]
#[case::short_fraction("2026-01-01T00:00:00.5", 1_767_225_600_i64)]
#[case::seven_fraction_digits("2026-01-01T00:00:00.1234567Z", 1_767_225_600_i64)]
#[case::empty_fraction("2026-01-01T00:00:00.Z", 1_767_225_600_i64)]
#[case::leap_day("2024-02-29T12:00:00Z", 1_709_208_000_i64)]
fn reads_the_timestamp_forms(#[case] value: &str, #[case] expected: i64) {
    assert_eq!(parse_saml_time(value), Some(expected));
}

#[rstest]
#[case::offset("2026-01-01T00:00:00+00:00")]
#[case::unpadded_month("2026-1-01T00:00:00Z")]
#[case::z_before_fraction("2026-01-01T00:00:00Z.1")]
#[case::letter_fraction("2026-01-01T00:00:00.abcZ")]
#[case::date_only("2026-01-01")]
#[case::space_separator("2026-01-01 00:00:00")]
#[case::month_thirteen("2026-13-01T00:00:00Z")]
#[case::day_thirty_february("2026-02-30T00:00:00Z")]
#[case::not_a_leap_day("2023-02-29T00:00:00Z")]
#[case::hour_twenty_four("2026-01-01T24:00:00Z")]
#[case::empty("")]
#[case::epoch_number("1767225600")]
#[case::trailing_z_twice("2026-01-01T00:00:00ZZ")]
fn refuses_other_timestamps(#[case] value: &str) {
    assert_eq!(parse_saml_time(value), None);
}

#[test]
fn the_clock_drift_is_python3_sams_three_hundred_seconds() {
    assert_eq!(ALLOWED_CLOCK_DRIFT, 300);
}

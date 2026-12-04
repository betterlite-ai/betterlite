#![cfg(test)]
use super::{LifetimeValue, UpstreamLifetime, classify_upstream_lifetime};
use rstest::rstest;

#[rstest]
#[case::absent("null", UpstreamLifetime::Unspecified)]
#[case::boolean("true", UpstreamLifetime::Unspecified)]
#[case::array("[]", UpstreamLifetime::Unspecified)]
#[case::object("{}", UpstreamLifetime::Unspecified)]
#[case::invalid("\"1__0\"", UpstreamLifetime::Unspecified)]
#[case::trailing("\"10_\"", UpstreamLifetime::Unspecified)]
#[case::leading("\"_10\"", UpstreamLifetime::Unspecified)]
#[case::nan("\"NaN\"", UpstreamLifetime::Unspecified)]
#[case::infinity("\"Infinity\"", UpstreamLifetime::Unspecified)]
#[case::negative_infinity("\"-inf\"", UpstreamLifetime::Unspecified)]
#[case::zero("0", UpstreamLifetime::Expired)]
#[case::negative_zero("-0.0", UpstreamLifetime::Expired)]
#[case::negative("-0.1", UpstreamLifetime::Expired)]
#[case::fraction("0.4", UpstreamLifetime::Seconds(1))]
#[case::truncate("3600.9", UpstreamLifetime::Seconds(3600))]
#[case::space("\" 12 \"", UpstreamLifetime::Seconds(12))]
#[case::underscore("\"1_0\"", UpstreamLifetime::Seconds(10))]
#[case::exponent("\"1e3\"", UpstreamLifetime::Seconds(1000))]
#[case::overflow("1e100", UpstreamLifetime::Seconds(i64::MAX))]
#[case::vertical_space(r#""\u000b12\u000b""#, UpstreamLifetime::Seconds(12))]
#[case::unicode_space(r#""\u00a012\u00a0""#, UpstreamLifetime::Unspecified)]
#[case::unicode_digits(r#""\u0661\u0662""#, UpstreamLifetime::Unspecified)]
fn classifies(#[case] input: &str, #[case] expected: UpstreamLifetime) {
    let value: Option<LifetimeValue> = serde_json::from_str(input).unwrap();
    assert_eq!(classify_upstream_lifetime(value.as_ref()), expected);
}

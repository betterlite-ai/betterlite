use std::collections::BTreeMap;

const LIMIT_PARAM: &str = "limit";
const API_KEY_PARAM: &str = "api_key";

#[derive(Clone, Default, Eq, PartialEq)]
pub struct SpendTotalsQuery {
    pub api_key: Option<String>,
    pub limit: LimitQuery,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LimitQuery {
    #[default]
    Absent,
    Value(i64),
    Invalid,
}

// the integer pydantic reads from text, and the side a magnitude past i64 fell off
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ParsedInteger {
    Value(i64),
    AboveSignedRange,
    BelowSignedRange,
    Invalid,
}

impl ParsedInteger {
    pub(crate) const fn value(self) -> Option<i64> {
        match self {
            Self::Value(value) => Some(value),
            Self::AboveSignedRange | Self::BelowSignedRange | Self::Invalid => None,
        }
    }
}

#[must_use]
pub fn decode_spend_totals_query(raw: &[u8]) -> SpendTotalsQuery {
    let values: BTreeMap<String, String> = form_urlencoded::parse(raw).into_owned().collect();
    let limit = values.get(LIMIT_PARAM).map_or(LimitQuery::Absent, |text| {
        parse_pydantic_integer(text)
            .value()
            .map_or(LimitQuery::Invalid, LimitQuery::Value)
    });
    SpendTotalsQuery {
        api_key: values.get(API_KEY_PARAM).cloned(),
        limit,
    }
}

// 2^63: one past i64::MAX, and the magnitude of i64::MIN
const I64_MIN_MAGNITUDE: u128 = 9_223_372_036_854_775_808;

// pydantic reads a JSON int from text: space, a sign, digit groups joined by single underscores and a zeros-only fraction; a magnitude past i64 keeps the sign it was written with
pub(crate) fn parse_pydantic_integer(text: &str) -> ParsedInteger {
    let trimmed = text.trim();
    let (negative, unsigned) = trimmed.strip_prefix('-').map_or_else(
        || (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
        |rest| (true, rest),
    );
    let (whole, fraction) = unsigned
        .split_once('.')
        .map_or((unsigned, None), |(whole, fraction)| {
            (whole, Some(fraction))
        });
    if let Some(decimals) = fraction
        && (decimals.is_empty() || !decimals.bytes().all(|byte| byte == b'0'))
    {
        return ParsedInteger::Invalid;
    }
    let Some(magnitude) = digit_magnitude(whole) else {
        return ParsedInteger::Invalid;
    };
    if negative && magnitude == I64_MIN_MAGNITUDE {
        return ParsedInteger::Value(i64::MIN);
    }
    match i64::try_from(magnitude) {
        Ok(value) if negative => ParsedInteger::Value(0_i64.saturating_sub(value)),
        Ok(value) => ParsedInteger::Value(value),
        Err(_overflow) if negative => ParsedInteger::BelowSignedRange,
        Err(_overflow) => ParsedInteger::AboveSignedRange,
    }
}

fn digit_magnitude(digits: &str) -> Option<u128> {
    let mut magnitude = 0_u128;
    let mut after_digit = false;
    for byte in digits.bytes() {
        if byte.is_ascii_digit() {
            let digit = u128::from(byte).checked_sub(u128::from(b'0'))?;
            magnitude = magnitude.saturating_mul(10).saturating_add(digit);
            after_digit = true;
        } else if byte == b'_' && after_digit {
            after_digit = false;
        } else {
            return None;
        }
    }
    after_digit.then_some(magnitude)
}

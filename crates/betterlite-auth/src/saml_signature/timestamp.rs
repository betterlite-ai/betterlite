use chrono::NaiveDate;

// python3-saml's ALLOWED_CLOCK_DRIFT, applied to the times in Conditions and nowhere else
pub const ALLOWED_CLOCK_DRIFT: i64 = 300_i64;

const LENGTH: usize = 19;
const SEPARATORS: [(usize, u8); 5] = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];

// parse_SAML_to_time: yyyy-mm-ddThh:mm:ss, UTC, an optional fraction that is ignored and an optional Z
pub fn parse_saml_time(value: &str) -> Option<i64> {
    let (seconds, fraction) = match value.split_once('.') {
        Some((seconds, fraction)) => (
            seconds,
            Some(fraction.strip_suffix('Z').unwrap_or(fraction)),
        ),
        None => (value.strip_suffix('Z').unwrap_or(value), None),
    };
    if let Some(digits) = fraction
        && !is_fraction(digits)
    {
        return None;
    }
    if seconds.len() != LENGTH || seconds.ends_with('Z') {
        return None;
    }
    let bytes = seconds.as_bytes();
    for (position, expected) in SEPARATORS {
        if bytes.get(position).copied() != Some(expected) {
            return None;
        }
    }
    let year = i32::try_from(decimal(bytes.get(0..4)?)?).ok()?;
    let month = decimal(bytes.get(5..7)?)?;
    let day = decimal(bytes.get(8..10)?)?;
    let hour = decimal(bytes.get(11..13)?)?;
    let minute = decimal(bytes.get(14..16)?)?;
    let second = decimal(bytes.get(17..19)?)?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let moment = date.and_hms_opt(hour, minute, second)?;
    Some(moment.and_utc().timestamp())
}

fn is_fraction(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_digit())
}

fn decimal(bytes: &[u8]) -> Option<u32> {
    let mut value = 0_u32;
    for byte in bytes {
        let digit = char::from(*byte).to_digit(10)?;
        value = value.checked_mul(10_u32)?.checked_add(digit)?;
    }
    Some(value)
}

mod tests;

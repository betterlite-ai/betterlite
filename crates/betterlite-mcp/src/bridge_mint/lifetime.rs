use serde::{Deserialize, de::IgnoredAny};

mod tests;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum LifetimeValue {
    Number(serde_json::Number),
    Text(String),
    Other(IgnoredAny),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpstreamLifetime {
    Seconds(i64),
    Unspecified,
    Expired,
}

#[must_use]
pub fn classify_upstream_lifetime(raw: Option<&LifetimeValue>) -> UpstreamLifetime {
    let numeric = match raw {
        Some(LifetimeValue::Number(number)) => number.as_f64(),
        Some(LifetimeValue::Text(text)) => parse_float(text),
        Some(LifetimeValue::Other(_)) | None => None,
    };
    let Some(value) = numeric.filter(|number| number.is_finite()) else {
        return UpstreamLifetime::Unspecified;
    };
    if value <= 0.0_f64 {
        return UpstreamLifetime::Expired;
    }
    let seconds = format!("{:.0}", value.trunc())
        .parse::<i64>()
        .unwrap_or(i64::MAX);
    UpstreamLifetime::Seconds(seconds.max(1))
}

fn parse_float(text: &str) -> Option<f64> {
    if !text.is_ascii() {
        return None;
    }
    let trimmed =
        text.trim_matches(|letter: char| letter.is_ascii_whitespace() || letter == '\u{b}');
    let mut previous_digit = false;
    let mut letters = trimmed.chars().peekable();
    while let Some(letter) = letters.next() {
        if letter == '_' && (!previous_digit || !letters.peek().is_some_and(char::is_ascii_digit)) {
            return None;
        }
        previous_digit = letter.is_ascii_digit();
    }
    trimmed.replace('_', "").parse().ok()
}

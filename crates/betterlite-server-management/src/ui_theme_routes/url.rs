use thiserror::Error;

use super::error::ThemeError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error("Invalid IPv6 URL")]
pub struct UrlSyntaxError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReferenceUrl<'value> {
    scheme: &'value str,
    netloc: &'value str,
}

// urlparse's scheme and netloc, including its invalid-bracket ValueError, for the checks here
fn parse_reference_url(value: &str) -> Result<ReferenceUrl<'_>, UrlSyntaxError> {
    let (scheme, rest) = split_scheme(value);
    let netloc = rest.strip_prefix("//").map_or("", |authority| {
        let end = authority
            .find(|character| matches!(character, '/' | '?' | '#'))
            .unwrap_or(authority.len());
        authority.get(..end).unwrap_or_default()
    });
    if netloc.contains('[') != netloc.contains(']') {
        return Err(UrlSyntaxError);
    }
    Ok(ReferenceUrl { scheme, netloc })
}

fn split_scheme(value: &str) -> (&str, &str) {
    let Some(colon) = value.find(':') else {
        return ("", value);
    };
    let (candidate, rest) = value.split_at(colon);
    let valid = candidate.starts_with(|character: char| character.is_ascii_alphabetic())
        && candidate.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        });
    if !valid {
        return ("", value);
    }
    (candidate, rest.get(1..).unwrap_or_default())
}

// _is_public_http_url: a nonblank string, an http(s) scheme and a nonempty netloc
pub fn is_public_http_url(value: &str) -> Result<bool, UrlSyntaxError> {
    let parsed = parse_reference_url(value.trim())?;
    let http =
        parsed.scheme.eq_ignore_ascii_case("http") || parsed.scheme.eq_ignore_ascii_case("https");
    Ok(http && !parsed.netloc.is_empty())
}

// _validate_public_image_url: null and blank are accepted, and everything else must pass the urlparse check
pub fn validate_public_image_url(field_name: &str, value: Option<&str>) -> Result<(), ThemeError> {
    let Some(text) = value.filter(|text| !text.trim().is_empty()) else {
        return Ok(());
    };
    let public =
        is_public_http_url(text).map_err(|error| ThemeError::Internal(error.to_string()))?;
    if public {
        return Ok(());
    }
    Err(ThemeError::InvalidUrl(format!(
        "Invalid {field_name}: must be an http(s) URL with a host. Local filesystem paths and non-http schemes are not allowed."
    )))
}

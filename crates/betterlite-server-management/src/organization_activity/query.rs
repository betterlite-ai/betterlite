use super::OrganizationActivityQuery;

// Starlette keeps a scalar's last value; page and page_size go through pydantic's int parsing
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidInteger {
    pub parameter: &'static str,
}

pub fn decode(raw_query: Option<&str>) -> Result<OrganizationActivityQuery, InvalidInteger> {
    let mut organization_ids = None;
    let mut exclude_organization_ids = None;
    let mut start_date = None;
    let mut end_date = None;
    let mut model = None;
    let mut api_key = None;
    let mut page = None;
    let mut page_size = None;
    for (name, value) in
        form_urlencoded::parse(raw_query.unwrap_or_default().as_bytes()).into_owned()
    {
        match name.as_str() {
            "organization_ids" => organization_ids = Some(value),
            "exclude_organization_ids" => exclude_organization_ids = Some(value),
            "start_date" => start_date = Some(value),
            "end_date" => end_date = Some(value),
            "model" => model = Some(value),
            "api_key" => api_key = Some(value),
            "page" => page = Some(value),
            "page_size" => page_size = Some(value),
            _ => {}
        }
    }
    Ok(OrganizationActivityQuery {
        organization_ids,
        exclude_organization_ids,
        start_date,
        end_date,
        model,
        api_key,
        page: parse_parameter(page.as_deref(), 1_i64, "page")?,
        page_size: parse_parameter(page_size.as_deref(), 10_i64, "page_size")?,
    })
}

fn parse_parameter(
    text: Option<&str>,
    default: i64,
    parameter: &'static str,
) -> Result<i64, InvalidInteger> {
    match text {
        None => Ok(default),
        Some(text) => parse_integer(text).ok_or(InvalidInteger { parameter }),
    }
}

// pydantic reads a JSON int from text: digits with single underscores, an optional sign, and a zero fraction
fn parse_integer(text: &str) -> Option<i64> {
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
        return None;
    }
    let magnitude = i128::try_from(parse_digits(whole)?).ok()?;
    let value = if negative {
        magnitude.checked_neg()?
    } else {
        magnitude
    };
    i64::try_from(value).ok()
}

fn parse_digits(digits: &str) -> Option<u128> {
    let mut magnitude = 0_u128;
    let mut after_digit = false;
    for byte in digits.bytes() {
        if byte.is_ascii_digit() {
            let digit = u128::from(byte).checked_sub(u128::from(b'0'))?;
            magnitude = magnitude.checked_mul(10)?.checked_add(digit)?;
            after_digit = true;
        } else if byte == b'_' && after_digit {
            after_digit = false;
        } else {
            return None;
        }
    }
    after_digit.then_some(magnitude)
}

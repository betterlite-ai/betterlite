use thiserror::Error;

use crate::list_api::plan::query::decode_list_query;

// LiteLLM caps both SCIM directories at its own page size, whatever count the caller asked for
pub const SCIM_MAX_PAGE_SIZE: u64 = 100;
const DEFAULT_START_INDEX: u64 = 1;
const DEFAULT_COUNT: u64 = 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScimListQuery {
    pub start_index: u64,
    pub count: u64,
    pub filter: Option<String>,
}

impl ScimListQuery {
    // Prisma's skip/take: startIndex counts from 1, and take is the count capped at the SCIM page size
    #[must_use]
    pub fn window(&self) -> (i64, i64) {
        let offset = i64::try_from(self.start_index.saturating_sub(1)).unwrap_or(i64::MAX);
        let limit = i64::try_from(self.count.min(SCIM_MAX_PAGE_SIZE)).unwrap_or(i64::MAX);
        (offset, limit)
    }
}

// the three fields FastAPI reports when a query value fails its declared int type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ScimListQueryError {
    #[error("startIndex is not an integer")]
    StartIndexType,
    #[error("startIndex must be greater than or equal to 1")]
    StartIndexRange,
    #[error("count is not an integer")]
    CountType,
    #[error("count must be greater than or equal to 0")]
    CountRange,
}

impl ScimListQueryError {
    #[must_use]
    pub const fn field(&self) -> &'static str {
        match self {
            Self::StartIndexType | Self::StartIndexRange => "startIndex",
            Self::CountType | Self::CountRange => "count",
        }
    }

    // the pydantic error codes FastAPI reports for a typed query parameter
    #[must_use]
    pub const fn issue_type(&self) -> &'static str {
        match self {
            Self::StartIndexType | Self::CountType => "int_parsing",
            Self::StartIndexRange | Self::CountRange => "greater_than_equal",
        }
    }

    #[must_use]
    pub const fn message(&self) -> &'static str {
        match self {
            Self::StartIndexType | Self::CountType => {
                "Input should be a valid integer, unable to parse string as an integer"
            }
            Self::StartIndexRange => "Input should be greater than or equal to 1",
            Self::CountRange => "Input should be greater than or equal to 0",
        }
    }
}

// pydantic reads a query int as one sign, digits with single underscores, and an all-zero fraction
fn fastapi_integer(text: &str) -> Option<i128> {
    let trimmed = text.trim_matches(char::is_whitespace);
    let (negative, digits) = match trimmed.as_bytes().first() {
        Some(b'-') => (true, trimmed.get(1..)?),
        Some(b'+') => (false, trimmed.get(1..)?),
        Some(_) | None => (false, trimmed),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value: i128 = 0;
    let mut after_underscore = true;
    let mut fraction: Option<&str> = None;
    for (index, character) in digits.char_indices() {
        match character {
            '_' if after_underscore => return None,
            '_' => after_underscore = true,
            '0'..='9' => {
                let Some(digit) = character.to_digit(10) else {
                    return None;
                };
                value = value.saturating_mul(10).saturating_add(i128::from(digit));
                after_underscore = false;
            }
            '.' => {
                fraction = Some(digits.get(index.saturating_add(1)..)?);
                break;
            }
            _ => return None,
        }
    }
    if after_underscore {
        return None;
    }
    if let Some(rest) = fraction
        && (rest.is_empty() || !rest.bytes().all(|byte| byte == b'0'))
    {
        return None;
    }
    if negative {
        return Some(value.saturating_neg());
    }
    Some(value)
}

fn bounded(
    value: Option<&String>,
    default: u64,
    minimum: i128,
    type_error: ScimListQueryError,
    range_error: ScimListQueryError,
) -> Result<u64, ScimListQueryError> {
    let Some(received) = value else {
        return Ok(default);
    };
    let Some(parsed) = fastapi_integer(received) else {
        return Err(type_error);
    };
    if parsed < minimum {
        return Err(range_error);
    }
    Ok(u64::try_from(parsed).unwrap_or(u64::MAX))
}

pub fn decode_scim_list_query(raw: &[u8]) -> Result<ScimListQuery, ScimListQueryError> {
    let decoded = decode_list_query(raw);
    Ok(ScimListQuery {
        start_index: bounded(
            decoded.last_value.get("startIndex"),
            DEFAULT_START_INDEX,
            1,
            ScimListQueryError::StartIndexType,
            ScimListQueryError::StartIndexRange,
        )?,
        count: bounded(
            decoded.last_value.get("count"),
            DEFAULT_COUNT,
            0,
            ScimListQueryError::CountType,
            ScimListQueryError::CountRange,
        )?,
        filter: decoded.last_value.get("filter").cloned(),
    })
}

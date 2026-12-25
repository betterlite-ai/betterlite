use thiserror::Error;

use crate::list_api::plan::query::decode_list_query;
use betterlite_server_management::user_activity::query::parse_int_text;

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

fn bounded(
    value: Option<&String>,
    default: u64,
    minimum: i64,
    type_error: ScimListQueryError,
    range_error: ScimListQueryError,
) -> Result<u64, Vec<ScimListQueryError>> {
    let Some(received) = value else {
        return Ok(default);
    };
    let Some(parsed) = parse_int_text(received) else {
        return Err(vec![type_error]);
    };
    if parsed < minimum {
        return Err(vec![range_error]);
    }
    Ok(u64::try_from(parsed).unwrap_or(u64::MAX))
}

pub fn decode_scim_list_query(raw: &[u8]) -> Result<ScimListQuery, Vec<ScimListQueryError>> {
    let decoded = decode_list_query(raw);
    let mut issues = Vec::new();
    let start_index = match bounded(
        decoded.last_value.get("startIndex"),
        DEFAULT_START_INDEX,
        1,
        ScimListQueryError::StartIndexType,
        ScimListQueryError::StartIndexRange,
    ) {
        Ok(value) => value,
        Err(mut errors) => {
            issues.append(&mut errors);
            DEFAULT_START_INDEX
        }
    };
    let count = match bounded(
        decoded.last_value.get("count"),
        DEFAULT_COUNT,
        0,
        ScimListQueryError::CountType,
        ScimListQueryError::CountRange,
    ) {
        Ok(value) => value,
        Err(mut errors) => {
            issues.append(&mut errors);
            DEFAULT_COUNT
        }
    };
    if !issues.is_empty() {
        return Err(issues);
    }
    Ok(ScimListQuery {
        start_index,
        count,
        filter: decoded.last_value.get("filter").cloned(),
    })
}

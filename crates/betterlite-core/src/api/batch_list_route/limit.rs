pub const MIN_BATCH_LIST_LIMIT: i64 = 0;
pub const MAX_BATCH_LIST_LIMIT: i64 = 100;

// validate_batch_list_limit: None and 0..=100 pass; the two failures name the bound and the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BatchListLimitError {
    #[error(
        "Invalid 'limit': integer below minimum value. Expected a value >= 0, but got {limit} instead."
    )]
    BelowMinimum { limit: i64 },
    #[error(
        "Invalid 'limit': integer above maximum value. Expected a value <= 100, but got {limit} instead."
    )]
    AboveMaximum { limit: i64 },
}

impl BatchListLimitError {
    // The openai_code ProxyException stores separately; to_dict never emits it.
    #[must_use]
    pub const fn openai_code(&self) -> &'static str {
        match self {
            Self::BelowMinimum { .. } => "integer_below_min_value",
            Self::AboveMaximum { .. } => "integer_above_max_value",
        }
    }

    #[must_use]
    pub const fn limit(&self) -> i64 {
        match self {
            Self::BelowMinimum { limit } | Self::AboveMaximum { limit } => *limit,
        }
    }
}

pub const fn validate_batch_list_limit(limit: Option<i64>) -> Result<(), BatchListLimitError> {
    match limit {
        None => Ok(()),
        Some(value) if value < MIN_BATCH_LIST_LIMIT => {
            Err(BatchListLimitError::BelowMinimum { limit: value })
        }
        Some(value) if value > MAX_BATCH_LIST_LIMIT => {
            Err(BatchListLimitError::AboveMaximum { limit: value })
        }
        Some(_accepted) => Ok(()),
    }
}

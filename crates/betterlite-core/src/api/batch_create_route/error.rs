use thiserror::Error;

// create_batch's own raises before and around the provider call, each with the status LiteLLM gives it
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BatchCreateRouteError {
    #[error(
        "Server configuration error: team metadata field 'enforced_batch_output_expires_after' is malformed - must contain 'anchor' and 'seconds' keys. Contact your team or proxy admin to fix this setting."
    )]
    ExpiryMalformed,
    #[error(
        "Server configuration error: team metadata field 'enforced_batch_output_expires_after' has invalid anchor '{anchor}' - must be 'created_at'. Contact your team or proxy admin to fix this setting."
    )]
    ExpiryAnchor { anchor: String },
    #[error("invalid literal for int() with base 10: {seconds}")]
    ExpirySeconds { seconds: String },
    #[error("Expected 1 model, got {count}")]
    TargetCount { count: usize },
    #[error("'{kind}' object has no attribute 'items'")]
    MetadataType { kind: &'static str },
    #[error("acreate_batch() missing 1 required keyword argument: '{name}'")]
    FieldMissing { name: &'static str },
    #[error("acreate_batch() got an unreadable {name}")]
    FieldType { name: &'static str },
    #[error("custom_llm_provider={name} is not supported for create_batch")]
    UnknownProvider { name: String },
}

impl BatchCreateRouteError {
    // the HTTPException statuses create_batch raises; any other failure is an internal error, a bad provider a bad request
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::TargetCount { .. } | Self::UnknownProvider { .. } => 400,
            Self::ExpiryMalformed
            | Self::ExpiryAnchor { .. }
            | Self::ExpirySeconds { .. }
            | Self::MetadataType { .. }
            | Self::FieldMissing { .. }
            | Self::FieldType { .. } => 500,
        }
    }

    // the raises that are an HTTPException with a {"error": ...} detail, which the handler mapper keeps as its message
    #[must_use]
    pub const fn is_detail(&self) -> bool {
        matches!(
            self,
            Self::ExpiryMalformed | Self::ExpiryAnchor { .. } | Self::TargetCount { .. }
        )
    }
}

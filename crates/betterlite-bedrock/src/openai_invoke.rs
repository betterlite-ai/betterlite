pub mod auth;
pub mod body;
pub mod params;
pub mod stream;
pub mod urls;

mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Invoke,
    Runtime,
}

impl Surface {
    pub const PROVIDER: &str = "bedrock";

    #[must_use]
    pub const fn uses_async_transform(self) -> bool {
        match self {
            Self::Invoke => false,
            Self::Runtime => true,
        }
    }
}

use crate::bedrock_settings::{BedrockError, ErrorHeaders, ErrorInput, HeaderError};

pub fn error_class(
    message: String,
    status_code: u16,
    headers: ErrorHeaders,
) -> Result<BedrockError, HeaderError> {
    BedrockError::try_from(ErrorInput {
        status_code,
        message,
        request: None,
        body: None,
        status_code_is_synthesized: false,
        headers: Some(headers),
        response: None,
    })
}

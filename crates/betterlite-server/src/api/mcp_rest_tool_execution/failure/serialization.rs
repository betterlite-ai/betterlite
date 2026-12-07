use std::error::Error as StdError;
use std::fmt::{self, Display, Formatter};
use std::sync::Arc;

use super::ToolCallFailure;

// The serde failure behind a Serialization reply, kept cloneable because the test fakes return a stored failure
#[derive(Clone, Debug)]
pub struct SerializationFailure {
    error: Arc<serde_json::Error>,
}

impl SerializationFailure {
    pub(super) fn new(error: serde_json::Error) -> Self {
        Self {
            error: Arc::new(error),
        }
    }
}

impl Display for SerializationFailure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(self.error.as_ref(), formatter)
    }
}

impl StdError for SerializationFailure {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.error.as_ref())
    }
}

impl From<serde_json::Error> for ToolCallFailure {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialization(SerializationFailure::new(error))
    }
}

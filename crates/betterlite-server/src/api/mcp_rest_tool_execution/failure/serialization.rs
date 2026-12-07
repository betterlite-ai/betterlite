use std::sync::Arc;

use super::ToolCallFailure;

// The serde error is behind an Arc because a test fake returns a stored failure, and serde_json::Error is not Clone
impl From<serde_json::Error> for ToolCallFailure {
    fn from(error: serde_json::Error) -> Self {
        Self::Serialization(Arc::new(error))
    }
}

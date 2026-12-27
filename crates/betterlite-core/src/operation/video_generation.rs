use betterlite_config::sections::settings::JsonValue;

use super::video_content::VideoContentRequest;
use crate::api::video_router_calls::types::VideoCallKind;

// The three JSON calls of the video create, list and status routes, each with its own SDK function and router method
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Generation,
    List,
    Status,
}

impl Job {
    #[must_use]
    pub const fn kind(self) -> VideoCallKind {
        match self {
            Self::Generation => VideoCallKind::Generation,
            Self::List => VideoCallKind::List,
            Self::Status => VideoCallKind::Status,
        }
    }
}

pub type VideoGenerationRequest = VideoContentRequest;
pub type VideoGenerationResult = JsonValue;

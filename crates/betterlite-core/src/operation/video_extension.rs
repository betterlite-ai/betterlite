use super::video_edit::VideoEditRequest;
use crate::api::video_router_calls::types::VideoReply;
use serde::Deserialize;

mod tests;

pub type VideoExtensionRequest = VideoEditRequest;
pub type VideoExtensionResult = VideoReply;

#[derive(Deserialize)]
pub(super) struct Extension {
    pub(super) seconds: String,
}

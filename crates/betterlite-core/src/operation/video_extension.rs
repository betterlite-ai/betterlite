use super::video_edit::{Arguments, VideoEditRequest};
use crate::api::video_router_calls::types::VideoReply;
use serde::Deserialize;

mod tests;

pub type VideoExtensionRequest = VideoEditRequest;
pub type VideoExtensionResult = VideoReply;

#[derive(Deserialize)]
pub(super) struct Extension {
    pub(super) seconds: String,
    #[serde(flatten)]
    pub(super) common: Arguments,
}

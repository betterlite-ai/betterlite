use betterlite_context::call_context::CallContext;

use super::error::DispatchError;
use super::video_edit::{rejected, route};
use crate::api::video_router_calls::types::VideoCallKind;
use crate::operation::video_edit::Job;
use crate::operation::video_extension::{VideoExtensionRequest, VideoExtensionResult};

pub async fn execute<Metadata, Client>(
    request: VideoExtensionRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoExtensionResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    route(request, Job::Extension, VideoCallKind::Extension)
        .await
        .map_err(rejected)
}

mod tests;

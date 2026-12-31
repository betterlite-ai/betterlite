use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::CallContext;

use super::error::DispatchError;
use super::video_content::{Target, invalid_reply, plan, rejected};
use crate::api::video_router_calls::calls::VideoRouterError;
use crate::api::video_router_calls::types::VideoReply;
use crate::operation::video_generation::{Job, VideoGenerationRequest, VideoGenerationResult};

pub async fn execute<Metadata, Client>(
    request: VideoGenerationRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoGenerationResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let job = Job::Generation;
    match plan(request, job.kind()).await? {
        Target::Direct(calls, args) => calls.call(job, args).await.map_err(rejected),
        Target::Router(calls, model, args) => {
            json(calls.avideo_generation(&model, args).await, job)
        }
    }
}

// a router error reaches the caller as route_request raises it, with no second try on the SDK function
pub(super) fn json(
    reply: Result<VideoReply, VideoRouterError>,
    job: Job,
) -> Result<JsonValue, DispatchError> {
    match reply.map_err(rejected)? {
        VideoReply::Json(video) => Ok(video),
        VideoReply::Bytes(_) => Err(invalid_reply(job.kind())),
    }
}

mod tests;

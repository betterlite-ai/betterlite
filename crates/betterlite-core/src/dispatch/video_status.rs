use betterlite_context::call_context::CallContext;

use super::error::DispatchError;
use super::video_content::{Target, plan, rejected};
use super::video_generation::json;
use crate::operation::video_generation::Job;
use crate::operation::video_status::{VideoStatusRequest, VideoStatusResult};

pub async fn execute<Metadata, Client>(
    request: VideoStatusRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoStatusResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let job = Job::Status;
    match plan(request, job.kind()).await? {
        Target::Direct(calls, args) => calls.call(job, args).await.map_err(rejected),
        Target::Router(calls, model, args) => json(calls.avideo_status(&model, args).await, job),
    }
}

mod tests;

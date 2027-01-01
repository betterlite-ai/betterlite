use betterlite_context::call_context::CallContext;

use super::error::DispatchError;
use super::video_content::{Target, plan, rejected};
use super::video_generation::json;
use crate::operation::video_generation::Job;
use crate::operation::video_list::{VideoListRequest, VideoListResult};

pub async fn execute<Metadata, Client>(
    request: VideoListRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoListResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let job = Job::List;
    match plan(request, job.kind()).await? {
        Target::Direct(calls, args) => calls.call(job, args).await.map_err(rejected),
        Target::Router(calls, model, args) => json(calls.avideo_list(&model, args).await, job),
    }
}

mod tests;

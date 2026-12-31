use betterlite_context::call_context::CallContext;

use super::error::DispatchError;
use super::video_content::{Target, invalid_reply, plan, rejected};
use crate::api::video_router_calls::types::{VideoCallKind, VideoReply};
use crate::operation::video_remix::{VideoRemixRequest, VideoRemixResult};

pub async fn execute<Metadata, Client>(
    request: VideoRemixRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoRemixResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let kind = VideoCallKind::Remix;
    match plan(request, kind).await? {
        Target::Direct(calls, args) => calls.remix(args.fields).await.map_err(rejected),
        Target::Router(calls, model, args) => {
            match calls.avideo_remix(&model, args).await.map_err(rejected)? {
                VideoReply::Json(video) => Ok(video),
                VideoReply::Bytes(_) => Err(invalid_reply(kind)),
            }
        }
    }
}

mod tests;

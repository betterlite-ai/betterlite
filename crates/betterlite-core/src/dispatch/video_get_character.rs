use betterlite_context::call_context::CallContext;
use futures_util::TryFutureExt as _;

use super::error::DispatchError;
use super::video_create_character::{dispatch, rejected};
use crate::api::video_router_calls::types::VideoCallKind;
use crate::operation::video_get_character::{VideoGetCharacterRequest, VideoGetCharacterResult};

pub fn execute<Metadata, Client>(
    request: VideoGetCharacterRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> impl Future<Output = Result<VideoGetCharacterResult, DispatchError>> + Send {
    let kind = VideoCallKind::GetCharacter;
    let plan = request.plan(kind);
    dispatch(request, plan, kind).map_err(rejected)
}

mod tests;

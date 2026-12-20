use betterlite_context::call_context::CallContext;

use super::error::DispatchError;
use super::video_create_character::{Target, rejected, select};
use crate::api::video_router_calls::types::VideoCallKind;
use crate::operation::video_get_character::{VideoGetCharacterRequest, VideoGetCharacterResult};

pub async fn execute<Metadata, Client>(
    request: VideoGetCharacterRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoGetCharacterResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let target = select(request, VideoCallKind::GetCharacter)?;
    match target {
        Target::Sdk(direct, args) => direct.call(args).await,
        Target::Routed(router, model, args) => router.avideo_get_character(&model, args).await,
    }
    .map_err(rejected)
}

mod tests;

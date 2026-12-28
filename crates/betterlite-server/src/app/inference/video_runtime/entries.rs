use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_core::operation::video_generation::Job;
use betterlite_error::error::ErrorClass;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_video::executor::VideoEntry;
use opentelemetry::Context;

use super::VideoSession;

pub(super) struct Entry(pub(super) VideoCallKind);

fn class(error: VideoRouterError) -> ErrorClass {
    match error {
        VideoRouterError::Mapped { class, .. }
        | VideoRouterError::MappedWithHeaders { class, .. } => class,
        VideoRouterError::NotFound(source) => plain_error(&source.to_string()),
    }
}

impl Entry {
    async fn selected(
        &self,
        sdk: &dyn VideoRouterCalls,
        args: VideoCallArgs,
    ) -> Result<VideoReply, ErrorClass> {
        let id = args
            .fields
            .get("model_info")
            .and_then(|info| info.get("id"))
            .and_then(JsonValue::as_str)
            .ok_or_else(|| plain_error("selected video deployment has no id"))?
            .to_owned();
        let reply = match self.0 {
            VideoCallKind::CreateCharacter => sdk.avideo_create_character(&id, args).await,
            VideoCallKind::GetCharacter => sdk.avideo_get_character(&id, args).await,
            VideoCallKind::Edit => sdk.avideo_edit(&id, args).await,
            VideoCallKind::Extension => sdk.avideo_extension(&id, args).await,
            VideoCallKind::Generation
            | VideoCallKind::List
            | VideoCallKind::Status
            | VideoCallKind::Content
            | VideoCallKind::Remix => return Err(plain_error("video job requires a job session")),
        };
        reply.map_err(class)
    }
}

#[async_trait]
impl VideoEntry for Entry {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        let context = Context::current();
        let missing = || plain_error("video call has no matching request session");
        let result = match context.get::<VideoSession>().ok_or_else(missing)? {
            VideoSession::Jobs(direct) => match self.0 {
                VideoCallKind::Content => direct.content(args.fields).await.map(VideoReply::Bytes),
                VideoCallKind::Remix => direct.remix(args.fields).await.map(VideoReply::Json),
                VideoCallKind::Generation => direct
                    .call(Job::Generation, args)
                    .await
                    .map(VideoReply::Json),
                VideoCallKind::List => direct.call(Job::List, args).await.map(VideoReply::Json),
                VideoCallKind::Status => direct.call(Job::Status, args).await.map(VideoReply::Json),
                VideoCallKind::CreateCharacter
                | VideoCallKind::GetCharacter
                | VideoCallKind::Edit
                | VideoCallKind::Extension => return Err(missing()),
            },
            VideoSession::Selected(sdk) => return self.selected(sdk.as_ref(), args).await,
        };
        result.map_err(class)
    }
}

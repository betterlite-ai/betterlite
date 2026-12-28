use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::VideoCallKind::{
    self, Content, CreateCharacter, Edit, Extension, Generation, GetCharacter, List, Remix, Status,
};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_core::operation::video_edit::Job as EditJob;
use betterlite_core::operation::video_generation::Job;
use betterlite_error::error::ErrorClass;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_video::executor::VideoEntry;
use opentelemetry::Context;

use super::VideoSession::{self, Edits, Jobs, Selected};

pub(super) struct Entry(pub(super) VideoCallKind);

fn class(error: VideoRouterError) -> ErrorClass {
    match error {
        VideoRouterError::Mapped { class, .. }
        | VideoRouterError::MappedWithHeaders { class, .. } => class,
        VideoRouterError::NotFound(source) => plain_error(&source.to_string()),
    }
}

#[async_trait]
impl VideoEntry for Entry {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        let context = Context::current();
        let missing = || plain_error("video call has no matching request session");
        let session = context.get::<VideoSession>().ok_or_else(missing)?;
        let deployment_id = || {
            args.fields
                .get("model_info")
                .and_then(|info| info.get("id"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .ok_or_else(|| plain_error("selected video deployment has no id"))
        };
        let result = match (session, self.0) {
            (Jobs(sdk), Content) => sdk.content(args.fields).await.map(VideoReply::Bytes),
            (Jobs(sdk), Remix) => sdk.remix(args.fields).await.map(VideoReply::Json),
            (Jobs(sdk), Generation) => sdk.call(Job::Generation, args).await.map(VideoReply::Json),
            (Jobs(sdk), List) => sdk.call(Job::List, args).await.map(VideoReply::Json),
            (Jobs(sdk), Status) => sdk.call(Job::Status, args).await.map(VideoReply::Json),
            (Selected(sdk), CreateCharacter) => {
                sdk.avideo_create_character(&deployment_id()?, args).await
            }
            (Selected(sdk), GetCharacter) => {
                sdk.avideo_get_character(&deployment_id()?, args).await
            }
            (Edits(sdk), Edit) => sdk.invoke(EditJob::Edit, args).await,
            (Edits(sdk), Extension) => sdk.invoke(EditJob::Extension, args).await,
            (
                Edits(_),
                CreateCharacter | GetCharacter | Generation | List | Status | Content | Remix,
            )
            | (Selected(_), Edit | Extension)
            | (Jobs(_), CreateCharacter | GetCharacter | Edit | Extension)
            | (Selected(_), Generation | List | Status | Content | Remix) => return Err(missing()),
        };
        result.map_err(class)
    }
}

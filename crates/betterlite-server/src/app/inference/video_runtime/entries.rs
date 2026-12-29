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
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_video::executor::VideoEntry;

use super::VideoSession::{self, Characters, Edits, Jobs};

pub(super) struct Entry {
    pub(super) kind: VideoCallKind,
    pub(super) session: VideoSession,
}

fn mapped(error: VideoRouterError) -> GenericError {
    match error {
        VideoRouterError::Mapped { class, .. } => GenericError::from(class),
        VideoRouterError::MappedWithHeaders { class, headers, .. } => {
            GenericError::from(class).with_response_headers(headers.into_iter().collect())
        }
        VideoRouterError::NotFound(source) => GenericError::from(plain_error(&source.to_string())),
    }
}

fn with_model(mut reply: VideoReply, id: Option<String>) -> VideoReply {
    if let (VideoReply::Json(JsonValue::Object(fields)), Some(model_id)) = (&mut reply, id)
        && let JsonValue::Object(params) = fields
            .entry("_hidden_params".to_owned())
            .or_insert_with(|| JsonValue::Object(Object::new()))
    {
        params
            .entry("model_id")
            .or_insert_with(|| JsonValue::from(model_id));
    }
    reply
}

#[async_trait]
impl VideoEntry for Entry {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        self.call_with_headers(args)
            .await
            .map_err(|error| error.class())
    }

    async fn call_with_headers(&self, args: VideoCallArgs) -> Result<VideoReply, GenericError> {
        let model_id = args
            .fields
            .get("model_info")
            .and_then(|info| info.get("id"))
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let result = match (&self.session, self.kind) {
            (Jobs(sdk), Content) => sdk.content(args.fields).await.map(VideoReply::Bytes),
            (Jobs(sdk), Remix) => sdk.remix(args.fields).await.map(VideoReply::Json),
            (Jobs(sdk), Generation) => sdk.call(Job::Generation, args).await.map(VideoReply::Json),
            (Jobs(sdk), List) => sdk.call(Job::List, args).await.map(VideoReply::Json),
            (Jobs(sdk), Status) => sdk.call(Job::Status, args).await.map(VideoReply::Json),
            (Characters(sdk), CreateCharacter | GetCharacter) => {
                let id = model_id
                    .as_deref()
                    .ok_or_else(|| plain_error("selected video deployment has no id"))?;
                sdk.invoke(args, Some(id)).await
            }
            (Edits(sdk), Edit) => sdk.invoke(EditJob::Edit, args).await,
            (Edits(sdk), Extension) => sdk.invoke(EditJob::Extension, args).await,
            (
                Edits(_),
                CreateCharacter | GetCharacter | Generation | List | Status | Content | Remix,
            )
            | (Characters(_), Edit | Extension)
            | (Jobs(_), CreateCharacter | GetCharacter | Edit | Extension)
            | (Characters(_), Generation | List | Status | Content | Remix) => {
                return Err(GenericError::from(plain_error(
                    "video call has no matching request session",
                )));
            }
        };
        result
            .map(|reply| with_model(reply, model_id))
            .map_err(mapped)
    }
}

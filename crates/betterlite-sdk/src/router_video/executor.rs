use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_error::error::ErrorClass;
use betterlite_openai::videos::VideoOptions;

use super::upload::take_upload;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

// One B3338-B3342 async entry point as a route group calls it directly; a failure is the class its exception_type mapping gave it.
#[async_trait]
pub trait VideoEntry: Send + Sync {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass>;

    async fn call_with_headers(&self, args: VideoCallArgs) -> Result<VideoReply, GenericError> {
        self.call(args).await.map_err(GenericError::from)
    }
}

// The entry point behind each of the nine video call types.
pub struct VideoEntries {
    pub generation: Arc<dyn VideoEntry>,
    pub list: Arc<dyn VideoEntry>,
    pub status: Arc<dyn VideoEntry>,
    pub content: Arc<dyn VideoEntry>,
    pub remix: Arc<dyn VideoEntry>,
    pub create_character: Arc<dyn VideoEntry>,
    pub get_character: Arc<dyn VideoEntry>,
    pub edit: Arc<dyn VideoEntry>,
    pub extension: Arc<dyn VideoEntry>,
}

// factory_function's original_function for one video call type: the attempt's arguments become the entry point's fields and file.
pub struct VideoCallExecutor {
    pub kind: VideoCallKind,
    pub entry: Arc<dyn VideoEntry>,
}

// _initialize_video_endpoints' nine async call types, in LiteLLM's order.
#[must_use]
pub fn video_executors(entries: VideoEntries) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    let VideoEntries {
        generation,
        list,
        status,
        content,
        remix,
        create_character,
        get_character,
        edit,
        extension,
    } = entries;
    [
        (VideoCallKind::Generation, generation),
        (VideoCallKind::List, list),
        (VideoCallKind::Status, status),
        (VideoCallKind::Content, content),
        (VideoCallKind::Remix, remix),
        (VideoCallKind::CreateCharacter, create_character),
        (VideoCallKind::GetCharacter, get_character),
        (VideoCallKind::Edit, edit),
        (VideoCallKind::Extension, extension),
    ]
    .into_iter()
    .map(|(kind, entry)| {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(VideoCallExecutor { kind, entry });
        (kind.name().to_owned(), executor)
    })
    .collect()
}

// The file argument each SDK signature names; a call without one takes every key as a field.
const fn file_argument(kind: VideoCallKind) -> Option<&'static str> {
    match kind {
        VideoCallKind::Generation => Some("input_reference"),
        VideoCallKind::CreateCharacter | VideoCallKind::Edit => Some("video"),
        VideoCallKind::List
        | VideoCallKind::Status
        | VideoCallKind::Content
        | VideoCallKind::Remix
        | VideoCallKind::GetCharacter
        | VideoCallKind::Extension => None,
    }
}

#[async_trait]
impl GenericCallExecutor for VideoCallExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let mut args = request.args;
        let mut uploads = Vec::new();
        if let Some(field) = file_argument(self.kind)
            && let Some(upload) = take_upload(&mut args, field)?
        {
            uploads.push(upload);
        }
        let unconverted = |error: serde_json::Error| {
            let message = format!("the {} call does not convert: {error}", self.kind.name());
            GenericError::from(plain_error(&message))
        };
        let fields: VideoOptions = serde_json::to_value(&args)
            .and_then(serde_json::from_value)
            .map_err(unconverted)?;
        // B6021's attempt took specific_deployment out before selection, so the entry point never reads it
        let call = VideoCallArgs {
            fields,
            uploads,
            specific_deployment: false,
        };
        match self.entry.call_with_headers(call).await? {
            VideoReply::Json(value) => serde_json::from_value(value)
                .map(GenericOutcome::Json)
                .map_err(unconverted),
            VideoReply::Bytes(bytes) => Ok(GenericOutcome::Bytes(bytes)),
        }
    }
}

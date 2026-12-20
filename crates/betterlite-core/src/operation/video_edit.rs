use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use serde::Deserialize;

use super::video_extension::Extension;
use crate::api::bfl::edit::media::SuppliedMedia;
use crate::api::video_edit_call::VideoEditCall;
use crate::api::video_edit_transport::config::{Headers, Params};
use crate::api::video_extension_call::VideoExtensionCall;
use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::route::VideoRouteView;
use crate::api::video_router_calls::types::{VideoCallArgs, VideoReply};

mod tests;

pub type VideoEditResult = VideoReply;
pub struct Routing {
    pub view: Arc<dyn VideoRouteView + Send + Sync>,
    pub calls: Arc<dyn VideoRouterCalls>,
}

pub struct VideoEditRequest {
    pub args: VideoCallArgs,
    pub direct: Arc<dyn Calls>,
    pub routing: Option<Routing>,
    pub user_model: Option<String>,
    pub team: Option<String>,
    pub admin: bool,
}

pub enum Input<'call> {
    Edit(VideoEditCall<'call>),
    Extension(VideoExtensionCall<'call>),
}

#[async_trait]
pub trait Calls: Send + Sync {
    async fn invoke(&self, input: Input<'_>) -> Result<VideoReply, VideoRouterError>;
}

#[derive(Deserialize)]
pub(super) struct Arguments {
    video_id: String,
    prompt: String,
    custom_llm_provider: Option<String>,
    extra_headers: Option<Headers>,
    extra_query: Option<Params>,
    extra_body: Option<Params>,
    timeout: Option<f64>,
    #[serde(flatten)]
    pub(super) kwargs: Params,
}

#[derive(Clone, Copy)]
pub enum Job {
    Edit,
    Extension,
}

#[must_use]
pub fn invalid(message: String) -> VideoRouterError {
    let details = ResponseDetails::for_provider(message.clone(), None, "");
    VideoRouterError::Mapped {
        class: ErrorClass::BadRequest(Box::new(details)),
        message,
    }
}

impl Job {
    pub async fn direct(
        self,
        calls: &dyn Calls,
        args: VideoCallArgs,
    ) -> Result<VideoReply, VideoRouterError> {
        let data = JsonValue::Object(args.fields);
        let (named, seconds) = match self {
            Self::Edit => (
                serde_path_to_error::deserialize(data)
                    .map_err(|error| invalid(error.to_string()))?,
                None,
            ),
            Self::Extension => {
                let extension: Extension = serde_path_to_error::deserialize(data)
                    .map_err(|error| invalid(error.to_string()))?;
                (extension.common, Some(extension.seconds))
            }
        };
        let timeout = named.duration()?;
        let media = args
            .uploads
            .into_iter()
            .next()
            .map(|upload| SuppliedMedia::Bytes(upload.bytes));
        let input = match seconds.as_deref() {
            Some(value) => Input::Extension(VideoExtensionCall {
                video_id: &named.video_id,
                prompt: &named.prompt,
                seconds: value,
                timeout,
                custom_llm_provider: named.custom_llm_provider.as_deref(),
                extra_headers: named.extra_headers.as_ref(),
                extra_query: named.extra_query.as_ref(),
                extra_body: named.extra_body.as_ref(),
                kwargs: &named.kwargs,
            }),
            None => Input::Edit(VideoEditCall {
                video_id: &named.video_id,
                prompt: &named.prompt,
                timeout,
                video: media.as_ref(),
                custom_llm_provider: named.custom_llm_provider.as_deref(),
                extra_headers: named.extra_headers.as_ref(),
                extra_query: named.extra_query.as_ref(),
                extra_body: named.extra_body.as_ref(),
                kwargs: &named.kwargs,
            }),
        };
        calls.invoke(input).await
    }
}
impl Arguments {
    fn duration(&self) -> Result<Option<Duration>, VideoRouterError> {
        self.timeout
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_error| invalid("invalid timeout".to_owned()))
    }
}

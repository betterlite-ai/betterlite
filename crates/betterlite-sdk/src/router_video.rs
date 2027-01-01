pub mod client;
pub mod executor;
mod upload;

mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_models::decisions::Json;

use self::upload::upload_json;
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::GenericOutcome;
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::AttemptScope;
use crate::router_generic::{CUSTOM_LLM_PROVIDER, MODEL, RouterGeneric, SPECIFIC_DEPLOYMENT};
use crate::router_single_calls::support::router_from_generic;

// async_wrapper's second named parameter, which it never passes on
const CLIENT: &str = "client";

// B6021's dispatch by call type name, a port so a test can stand in for the whole router.
#[async_trait]
pub trait GenericDispatch: Send + Sync {
    async fn dispatch(
        &self,
        kind: VideoCallKind,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError>;
}

#[async_trait]
impl GenericDispatch for RouterGeneric {
    async fn dispatch(
        &self,
        kind: VideoCallKind,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        self.dispatch_generic_call_type(kind.name(), request, scope)
            .await
    }
}

// B9944's VideoRouterCalls over the router's generic call, as factory_function's async_wrapper sends the nine video call types.
pub struct RouterVideo {
    pub generic: Arc<dyn GenericDispatch>,
    pub scope: AttemptScope,
}

macro_rules! video_router_calls {
    ($($method:ident => $kind:ident),* $(,)?) => {
        #[async_trait]
        impl VideoRouterCalls for RouterVideo {
            $(async fn $method(
                &self,
                model: &str,
                args: VideoCallArgs,
            ) -> Result<VideoReply, VideoRouterError> {
                self.route(VideoCallKind::$kind, model, args).await
            })*
        }
    };
}

video_router_calls!(
    avideo_generation => Generation,
    avideo_list => List,
    avideo_status => Status,
    avideo_content => Content,
    avideo_remix => Remix,
    avideo_create_character => CreateCharacter,
    avideo_get_character => GetCharacter,
    avideo_edit => Edit,
    avideo_extension => Extension,
);

impl RouterVideo {
    #[must_use]
    pub fn new<Router>(generic: Arc<Router>) -> Self
    where
        Router: GenericDispatch + 'static,
    {
        Self {
            generic,
            scope: AttemptScope::default(),
        }
    }

    // A failure keeps the class it reached the router with and never becomes NotFound, which only the route plan answers.
    async fn route(
        &self,
        kind: VideoCallKind,
        model: &str,
        args: VideoCallArgs,
    ) -> Result<VideoReply, VideoRouterError> {
        let request = generic_request(model, args)?;
        let outcome = self
            .generic
            .dispatch(kind, request, &self.scope)
            .await
            .map_err(|error| {
                let message = error.to_string();
                let failure = router_from_generic(error);
                let class = failure.class;
                match failure.response_headers {
                    Some(headers) => VideoRouterError::MappedWithHeaders {
                        class,
                        message,
                        headers: headers.into_iter().collect(),
                    },
                    None => VideoRouterError::Mapped { class, message },
                }
            })?;
        match outcome {
            GenericOutcome::Json(json) => serde_json::to_value(json)
                .map(VideoReply::Json)
                .map_err(|error| unconverted(&error)),
            GenericOutcome::Bytes(bytes) => Ok(VideoReply::Bytes(bytes)),
            GenericOutcome::Stream(_) | GenericOutcome::Http(_) => {
                let message = format!(
                    "the router answered {} with a stream or an HTTP reply",
                    kind.name()
                );
                Err(VideoRouterError::Mapped {
                    class: plain_error(&message),
                    message,
                })
            }
        }
    }
}

// async_wrapper binds custom_llm_provider and client as named parameters, so neither reaches the generic call.
fn generic_request(model: &str, args: VideoCallArgs) -> Result<RequestMap, VideoRouterError> {
    let VideoCallArgs {
        fields,
        uploads,
        specific_deployment,
    } = args;
    let mut request: RequestMap =
        serde_json::from_value(JsonValue::Object(fields)).map_err(|error| unconverted(&error))?;
    request.shift_remove(CUSTOM_LLM_PROVIDER);
    request.shift_remove(CLIENT);
    request.insert(String::from(MODEL), Json::Text(model.to_owned()));
    // B6021's attempt takes the flag out before selection, so it never reaches an entry point
    if specific_deployment {
        request.insert(String::from(SPECIFIC_DEPLOYMENT), Json::Bool(true));
    }
    for upload in uploads {
        let (field, file) = upload_json(upload).map_err(|error| unconverted(&error))?;
        request.insert(field, file);
    }
    Ok(request)
}

fn unconverted(error: &serde_json::Error) -> VideoRouterError {
    let message = format!("the video call does not convert to JSON: {error}");
    VideoRouterError::Mapped {
        class: plain_error(&message),
        message,
    }
}

use betterlite_context::call_context::CallContext;
use betterlite_error::envelope::WireField;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use futures_util::TryFutureExt as _;

use super::error::DispatchError;
use crate::api::video_router_calls::calls::VideoRouterError;
use crate::api::video_router_calls::route::VideoRoute;
use crate::api::video_router_calls::types::VideoCallKind;
use crate::operation::video_create_character::{
    VideoCreateCharacterRequest, VideoCreateCharacterResult,
};

pub fn execute<Metadata, Client>(
    request: VideoCreateCharacterRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> impl Future<Output = Result<VideoCreateCharacterResult, DispatchError>> + Send {
    let kind = VideoCallKind::CreateCharacter;
    let plan = request.plan(kind);
    dispatch(request, plan, kind).map_err(rejected)
}

pub(super) async fn dispatch(
    mut request: VideoCreateCharacterRequest,
    plan: VideoRoute,
    kind: VideoCallKind,
) -> Result<VideoCreateCharacterResult, VideoRouterError> {
    match plan {
        VideoRoute::Direct => request.direct.call(request.args).await,
        VideoRoute::NotFound { model } => Err(VideoRouterError::not_found(kind, &model)),
        VideoRoute::Router {
            model,
            specific_deployment,
        } => {
            let Some(router) = request.routing else {
                return Err(VideoRouterError::not_found(kind, &model));
            };
            request.args.specific_deployment = specific_deployment;
            let calls = router.calls;
            if kind == VideoCallKind::CreateCharacter {
                calls.avideo_create_character(&model, request.args).await
            } else {
                calls.avideo_get_character(&model, request.args).await
            }
        }
    }
}

pub(super) fn rejected(error: VideoRouterError) -> DispatchError {
    let (status, kind, param, message) = match error {
        VideoRouterError::NotFound(source) => {
            let status = ProxyModelNotFoundError::STATUS.as_u16();
            let message = source.detail.error;
            (status, WireField::Null, WireField::Null, message)
        }
        VideoRouterError::Mapped { class, message } => {
            let metadata = class.metadata();
            let status = metadata.status_code;
            (status, metadata.error_type, metadata.param, message)
        }
    };
    let text = |field| match field {
        WireField::Text(value) => Some(value),
        WireField::Missing(_) | WireField::Null => None,
    };
    DispatchError::Rejected {
        status,
        error_type: text(kind).unwrap_or_else(|| openai_error_type_for(status).to_owned()),
        param: text(param),
        code: status.to_string(),
        message,
    }
}

mod tests;

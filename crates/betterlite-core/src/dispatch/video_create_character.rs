use betterlite_context::call_context::CallContext;
use betterlite_error::envelope::WireField::{Missing, Null, Text};
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use futures_util::TryFutureExt as _;

use super::error::DispatchError;
use crate::api::video_router_calls::calls::VideoRouterError;
use crate::api::video_router_calls::route::VideoRoute;
use crate::api::video_router_calls::types::VideoCallKind as Kind;
use crate::api::video_router_calls::user_config::user_calls;
use crate::operation::video_create_character::{
    VideoCreateCharacterRequest, VideoCreateCharacterResult,
};
use Kind::{Content, Edit, Extension, Generation, List, Remix, Status};

pub fn execute<Metadata, Client>(
    request: VideoCreateCharacterRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> impl Future<Output = Result<VideoCreateCharacterResult, DispatchError>> + Send {
    let kind = Kind::CreateCharacter;
    let plan = request.plan(kind);
    dispatch(request, plan, kind).map_err(rejected)
}

pub(super) async fn dispatch(
    request: VideoCreateCharacterRequest,
    plan: VideoRoute,
    kind: Kind,
) -> Result<VideoCreateCharacterResult, VideoRouterError> {
    let mut args = request.args;
    let (calls, model) = match plan {
        VideoRoute::Direct => return request.direct.call(args).await,
        VideoRoute::NotFound { model } => return Err(VideoRouterError::not_found(kind, &model)),
        VideoRoute::Router {
            model,
            specific_deployment,
        } => {
            let Some(routing) = request.routing else {
                return Err(VideoRouterError::not_found(kind, &model));
            };
            args.specific_deployment = specific_deployment;
            (routing.calls, model)
        }
        VideoRoute::UserConfig { model } => {
            (user_calls(request.users.as_ref(), &mut args).await?, model)
        }
    };
    match kind {
        Kind::CreateCharacter => calls.avideo_create_character(&model, args).await,
        Kind::GetCharacter => calls.avideo_get_character(&model, args).await,
        Generation | List | Status | Content | Remix | Edit | Extension => {
            Err(VideoRouterError::not_found(kind, &model))
        }
    }
}

pub(super) fn rejected(error: VideoRouterError) -> DispatchError {
    let (status, kind, param, message) = match error {
        VideoRouterError::NotFound(source) => {
            let status = ProxyModelNotFoundError::STATUS.as_u16();
            (status, Null, Null, source.detail.error)
        }
        VideoRouterError::Mapped { class, message }
        | VideoRouterError::MappedWithHeaders { class, message, .. } => {
            let info = class.metadata();
            (info.status_code, info.error_type, info.param, message)
        }
    };
    let text = |field| match field {
        Text(value) => Some(value),
        Missing(_) | Null => None,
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

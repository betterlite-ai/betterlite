use std::sync::Arc;

use betterlite_context::call_context::CallContext;
use betterlite_error::envelope::WireField;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;

use super::error::DispatchError;
use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::route::VideoRoute;
use crate::api::video_router_calls::types::{VideoCallArgs, VideoCallKind};
use crate::operation::video_create_character::Direct;
use crate::operation::video_create_character::{
    VideoCreateCharacterRequest, VideoCreateCharacterResult,
};

pub async fn execute<Metadata, Client>(
    request: VideoCreateCharacterRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoCreateCharacterResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let target = select(request, VideoCallKind::CreateCharacter)?;
    match target {
        Target::Sdk(direct, args) => direct.call(args).await,
        Target::Routed(router, model, args) => router.avideo_create_character(&model, args).await,
    }
    .map_err(rejected)
}

pub(super) enum Target {
    Sdk(Arc<dyn Direct>, VideoCallArgs),
    Routed(Arc<dyn VideoRouterCalls>, String, VideoCallArgs),
}

pub(super) fn select(
    mut request: VideoCreateCharacterRequest,
    kind: VideoCallKind,
) -> Result<Target, DispatchError> {
    match request.plan(kind) {
        VideoRoute::Direct => Ok(Target::Sdk(request.direct, request.args)),
        VideoRoute::NotFound { model } => Err(rejected(VideoRouterError::not_found(kind, &model))),
        VideoRoute::Router {
            model,
            specific_deployment,
        } => {
            request.args.specific_deployment = specific_deployment;
            let routing = request
                .routing
                .ok_or_else(|| rejected(VideoRouterError::not_found(kind, &model)))?;
            Ok(Target::Routed(routing.calls, model, request.args))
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

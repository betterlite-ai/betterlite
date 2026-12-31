use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::CallContext;
use betterlite_error::envelope::WireField;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;
use betterlite_openai::videos::VideoOptions;

use super::error::DispatchError;
use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::route::{
    VideoRoute, VideoRouteInput, VideoRouteView, plan_video_route,
};
use crate::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use crate::api::video_router_calls::user_config::{USER_CONFIG, user_calls};
use crate::dispatch::llm_passthrough::route::RouteFlag;
use crate::operation::video_content::{Direct, VideoContentRequest, VideoContentResult};

pub(super) enum Target {
    Direct(Arc<dyn Direct>, VideoCallArgs),
    Router(Arc<dyn VideoRouterCalls>, String, VideoCallArgs),
}

pub struct VideoContentRejection {
    pub error: DispatchError,
    pub headers: BTreeMap<String, String>,
}
fn choose_route(request: &VideoContentRequest, kind: VideoCallKind) -> VideoRoute {
    let fields = &request.fields;
    let input = VideoRouteInput {
        kind,
        model: fields.get("model").and_then(JsonValue::as_str),
        team_id: request.team_id.as_deref(),
        is_proxy_admin_without_team: request.admin_without_team,
        has_api_key_or_base: has_api_key_or_base(fields),
        has_user_config: RouteFlag(fields.contains_key(USER_CONFIG)),
        user_model: request.user_model.as_deref(),
    };
    let view = request
        .view
        .as_deref()
        .map(|loaded| -> &dyn VideoRouteView { loaded });
    plan_video_route(&input, view)
}

pub(super) async fn plan(
    request: VideoContentRequest,
    kind: VideoCallKind,
) -> Result<Target, DispatchError> {
    let chosen = choose_route(&request, kind);
    let mut args = VideoCallArgs {
        fields: request.fields,
        uploads: request.uploads,
        specific_deployment: false,
    };
    match chosen {
        VideoRoute::Direct => Ok(Target::Direct(request.direct, args)),
        VideoRoute::Router {
            model,
            specific_deployment,
        } => {
            let proxy = request.router.and_then(|ports| ports.proxy);
            let calls = proxy.ok_or_else(|| invalid_reply(kind))?;
            args.specific_deployment = specific_deployment;
            Ok(Target::Router(calls, model, args))
        }
        VideoRoute::UserConfig { model } => {
            let ports = request.router.ok_or_else(|| invalid_reply(kind))?;
            let calls = user_calls(ports.users.as_ref(), &mut args)
                .await
                .map_err(rejected)?;
            Ok(Target::Router(calls, model, args))
        }
        VideoRoute::NotFound { model } => Err(rejected(VideoRouterError::not_found(kind, &model))),
    }
}

pub(super) fn invalid_reply(kind: VideoCallKind) -> DispatchError {
    DispatchError::Rejected {
        status: 500,
        error_type: openai_error_type_for(500).to_owned(),
        param: None,
        code: "500".to_owned(),
        message: format!(
            "the video router could not supply a {} response",
            kind.name()
        ),
    }
}

pub(super) fn rejected(error: VideoRouterError) -> DispatchError {
    let message = error.to_string();
    let (status, error_type, param) = match error {
        VideoRouterError::NotFound(_) => (
            ProxyModelNotFoundError::STATUS.as_u16(),
            WireField::MISSING,
            WireField::MISSING,
        ),
        VideoRouterError::Mapped { class, .. }
        | VideoRouterError::MappedWithHeaders { class, .. } => {
            let metadata = class.metadata();
            (metadata.status_code, metadata.error_type, metadata.param)
        }
    };
    DispatchError::Rejected {
        status,
        error_type: match error_type {
            WireField::Text(value) => value,
            WireField::Null | WireField::Missing(_) => openai_error_type_for(status).to_owned(),
        },
        param: match param {
            WireField::Text(value) => Some(value),
            WireField::Null | WireField::Missing(_) => None,
        },
        code: status.to_string(),
        message,
    }
}

const fn empty_rejection(error: DispatchError) -> VideoContentRejection {
    VideoContentRejection {
        error,
        headers: BTreeMap::new(),
    }
}
fn rejection(error: VideoRouterError) -> VideoContentRejection {
    let headers = error.headers();
    VideoContentRejection {
        error: rejected(error),
        headers,
    }
}
pub async fn execute_with_headers<Metadata, Client>(
    request: VideoContentRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoContentResult, Box<VideoContentRejection>>
where
    Metadata: Sync,
    Client: Sync,
{
    let kind = VideoCallKind::Content;
    let target = plan(request, kind)
        .await
        .map_err(empty_rejection)
        .map_err(Box::new)?;
    match target {
        Target::Direct(calls, args) => calls
            .content(args.fields)
            .await
            .map_err(rejection)
            .map_err(Box::new),
        Target::Router(calls, model, args) => match calls.avideo_content(&model, args).await {
            Ok(VideoReply::Bytes(bytes)) => Ok(bytes),
            Ok(VideoReply::Json(_)) => Err(Box::new(empty_rejection(invalid_reply(kind)))),
            Err(error) => Err(Box::new(rejection(error))),
        },
    }
}

pub async fn execute<Metadata, Client>(
    request: VideoContentRequest,
    context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoContentResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    execute_with_headers(request, context)
        .await
        .map_err(|refused| refused.error)
}
// route_request takes the credential shortcut on key presence, even for an explicit null.
#[must_use]
pub fn has_api_key_or_base(fields: &VideoOptions) -> bool {
    ["api_key", "api_base"]
        .iter()
        .any(|key| fields.contains_key(*key))
}

pub(crate) mod tests;

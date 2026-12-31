use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::CallContext;
use betterlite_error::envelope::WireField;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;

use super::error::DispatchError;
use crate::api::video_router_calls::calls::VideoRouterError;
use crate::api::video_router_calls::route::{
    VideoRoute, VideoRouteInput, VideoRouteView, plan_video_route,
};
use crate::api::video_router_calls::types::{VideoCallKind, VideoReply};
use crate::api::video_router_calls::user_config::{USER_CONFIG, user_calls};
use crate::dispatch::llm_passthrough::route::RouteFlag;
use crate::operation::video_edit::{Job, VideoEditRequest, VideoEditResult};

pub(super) mod tests;

pub async fn execute<Metadata, Client>(
    request: VideoEditRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<VideoEditResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    route(request, Job::Edit, VideoCallKind::Edit)
        .await
        .map_err(rejected)
}

pub(super) async fn route(
    request: VideoEditRequest,
    job: Job,
    kind: VideoCallKind,
) -> Result<VideoReply, VideoRouterError> {
    let chosen = choose_route(&request, kind);
    let mut args = request.args;
    let (calls, model) = match chosen {
        VideoRoute::Direct => return job.direct(request.direct.as_ref(), args).await,
        VideoRoute::NotFound { model } => return Err(VideoRouterError::not_found(kind, &model)),
        VideoRoute::Router {
            model,
            specific_deployment,
        } => {
            let ports = request
                .routing
                .ok_or_else(|| VideoRouterError::not_found(kind, &model))?;
            args.specific_deployment = specific_deployment;
            args.fields
                .insert("model".to_owned(), JsonValue::from(model.clone()));
            (ports.calls, model)
        }
        VideoRoute::UserConfig { model } => {
            (user_calls(request.users.as_ref(), &mut args).await?, model)
        }
    };
    match job {
        Job::Edit => calls.avideo_edit(&model, args).await,
        Job::Extension => calls.avideo_extension(&model, args).await,
    }
}

fn choose_route(request: &VideoEditRequest, kind: VideoCallKind) -> VideoRoute {
    let args = &request.args;
    let input = VideoRouteInput {
        kind,
        model: args.fields.get("model").and_then(JsonValue::as_str),
        team_id: request.team.as_deref(),
        is_proxy_admin_without_team: request.admin && request.team.is_none(),
        has_api_key_or_base: args.fields.contains_key("api_key")
            || args.fields.contains_key("api_base"),
        has_user_config: RouteFlag(args.fields.contains_key(USER_CONFIG)),
        user_model: request.user_model.as_deref(),
    };
    let view = request
        .routing
        .as_ref()
        .map(|ports| -> &dyn VideoRouteView { ports.view.as_ref() });
    plan_video_route(&input, view)
}

pub(super) fn rejected(error: VideoRouterError) -> DispatchError {
    let (status, error_type, param, code, message) = match error {
        VideoRouterError::NotFound(missing) => {
            let status = ProxyModelNotFoundError::STATUS.as_u16();
            (status, None, None, status.to_string(), missing.detail.error)
        }
        VideoRouterError::Mapped { class, message }
        | VideoRouterError::MappedWithHeaders { class, message, .. } => {
            let metadata = class.metadata();
            (
                metadata.status_code,
                text(metadata.error_type),
                text(metadata.param),
                metadata.openai_code.unwrap_or(metadata.code),
                message,
            )
        }
    };
    DispatchError::Rejected {
        status,
        error_type: error_type.unwrap_or_else(|| openai_error_type_for(status).to_owned()),
        param,
        code,
        message,
    }
}

fn text(field: WireField) -> Option<String> {
    match field {
        WireField::Text(text) => Some(text),
        WireField::Missing(_) | WireField::Null => None,
    }
}

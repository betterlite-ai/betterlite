use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;

use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::route::{
    VideoRoute, VideoRouteInput, VideoRouteView, plan_video_route,
};
use crate::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use crate::api::video_router_calls::user_config::{USER_CONFIG, VideoUserPorts};
use crate::dispatch::llm_passthrough::route::RouteFlag;

#[async_trait]
pub trait Direct: Send + Sync {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, VideoRouterError>;
}

pub struct Routing {
    pub view: Arc<dyn VideoRouteView + Send + Sync>,
    pub calls: Arc<dyn VideoRouterCalls>,
}

pub struct VideoCreateCharacterRequest {
    pub args: VideoCallArgs,
    pub team_id: Option<String>,
    pub admin: bool,
    pub user_model: Option<String>,
    pub direct: Arc<dyn Direct>,
    pub routing: Option<Routing>,
    pub users: Arc<VideoUserPorts>,
}

impl VideoCreateCharacterRequest {
    pub(crate) fn plan(&self, kind: VideoCallKind) -> VideoRoute {
        let fields = &self.args.fields;
        let input = VideoRouteInput {
            kind,
            model: fields.get("model").and_then(JsonValue::as_str),
            team_id: self.team_id.as_deref(),
            is_proxy_admin_without_team: self.admin && self.team_id.is_none(),
            has_api_key_or_base: fields.contains_key("api_key") || fields.contains_key("api_base"),
            has_user_config: RouteFlag(fields.contains_key(USER_CONFIG)),
            user_model: self.user_model.as_deref(),
        };
        let view = self
            .routing
            .as_ref()
            .map(|routing| -> &dyn VideoRouteView { routing.view.as_ref() });
        plan_video_route(&input, view)
    }
}

pub type VideoCreateCharacterResult = VideoReply;

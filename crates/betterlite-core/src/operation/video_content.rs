use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::videos::VideoOptions;

use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::route::VideoRouteView;

#[async_trait]
pub trait Direct: Send + Sync {
    async fn content(&self, fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError>;
    async fn remix(&self, fields: VideoOptions) -> Result<JsonValue, VideoRouterError>;
}

pub struct VideoContentRequest {
    pub fields: VideoOptions,
    pub team_id: Option<String>,
    pub admin_without_team: bool,
    pub user_model: Option<String>,
    pub view: Option<Arc<dyn VideoRouteView + Send + Sync>>,
    pub router: Option<Arc<dyn VideoRouterCalls>>,
    pub direct: Arc<dyn Direct>,
}

pub type VideoContentResult = Vec<u8>;

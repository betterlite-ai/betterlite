use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::videos::VideoOptions;

use super::video_generation::Job;
use crate::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use crate::api::video_router_calls::route::VideoRouteView;
use crate::api::video_router_calls::types::{VideoCallArgs, VideoUpload};
use crate::api::video_router_calls::user_config::VideoUserPorts;

#[async_trait]
pub trait Direct: Send + Sync {
    async fn content(&self, fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError>;
    async fn remix(&self, fields: VideoOptions) -> Result<JsonValue, VideoRouterError>;
    async fn call(&self, job: Job, args: VideoCallArgs) -> Result<JsonValue, VideoRouterError>;
}

pub struct VideoContentRequest {
    pub fields: VideoOptions,
    // the create route's input_reference file part, which the JSON fields cannot carry
    pub uploads: Vec<VideoUpload>,
    pub team_id: Option<String>,
    pub admin_without_team: bool,
    pub user_model: Option<String>,
    pub view: Option<Arc<dyn VideoRouteView + Send + Sync>>,
    // every route hands both ports; None is a request built for the direct call alone
    pub router: Option<VideoPorts>,
    pub direct: Arc<dyn Direct>,
}

pub struct VideoPorts {
    // None when the proxy has no router, where LiteLLM still runs the user_config branch
    pub proxy: Option<Arc<dyn VideoRouterCalls>>,
    pub users: Arc<VideoUserPorts>,
}

pub type VideoContentResult = Vec<u8>;

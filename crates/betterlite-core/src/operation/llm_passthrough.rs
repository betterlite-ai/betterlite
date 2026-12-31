use std::sync::Arc;

use crate::api::passthrough_call::{PassthroughCallArgs, PassthroughReply};
use crate::api::user_router_ports::UserRouterPorts;
use crate::api::video_router_calls::route::VideoRouteView;
use crate::dispatch::llm_passthrough::ports::{BlockedModels, PassthroughCallPort};
use crate::dispatch::llm_passthrough::route::PassthroughRouteInput;

pub type LlmPassthroughResult = PassthroughReply;

pub struct LlmPassthroughRequest {
    pub args: Box<PassthroughCallArgs>,
    pub route: PassthroughRouteInput,
    pub router: Option<Arc<dyn PassthroughCallPort>>,
    pub view: Option<Arc<dyn VideoRouteView + Send + Sync>>,
    pub blocked: Arc<dyn BlockedModels>,
    pub direct: Arc<dyn PassthroughCallPort>,
    // route_request's user_config branch builds its Router with or without the proxy's own
    pub user_router: Arc<dyn UserRouterPorts<dyn PassthroughCallPort>>,
}

use std::sync::Arc;

use crate::api::container_router_calls::types::{
    ContainerCallArgs, ContainerCalls, ContainerReply, ContainerRouteType,
};
use crate::api::user_router_ports::UserRouterPorts;

pub struct ContainerCallRequest {
    pub route: ContainerRouteType,
    pub args: ContainerCallArgs,
    // the CLI's --model, the one setting that lets a proxy without a router call the SDK
    pub user_model: Option<String>,
    pub router: Option<Arc<dyn ContainerCalls>>,
    pub direct: Arc<dyn ContainerCalls>,
    // given even without a router, since LiteLLM runs the user_config branch either way
    pub users: Arc<dyn UserRouterPorts<dyn ContainerCalls>>,
}

pub type ContainerCallResult = ContainerReply;

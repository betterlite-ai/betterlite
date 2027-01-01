#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerRouteInput<'request> {
    pub has_api_key_or_base: bool,
    pub has_user_config: bool,
    pub user_model: Option<&'request str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerRoute {
    Router,
    Direct,
    // _route_user_config_request: the call runs on a Router built from the request's user_config
    UserConfig,
    NotFound,
}

// route_llm_request's container branches: the api_key shortcut, then user_config, then the router, which tests no model
#[must_use]
pub const fn plan_container_route(
    input: &ContainerRouteInput<'_>,
    has_router: bool,
) -> ContainerRoute {
    if input.has_api_key_or_base {
        return if has_router {
            ContainerRoute::Router
        } else {
            ContainerRoute::Direct
        };
    }
    if input.has_user_config {
        return ContainerRoute::UserConfig;
    }
    if has_router {
        return ContainerRoute::Router;
    }
    if input.user_model.is_some() {
        return ContainerRoute::Direct;
    }
    ContainerRoute::NotFound
}

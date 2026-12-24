#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerRouteInput<'request> {
    pub has_api_key_or_base: bool,
    pub user_model: Option<&'request str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerRoute {
    Router,
    Direct,
    NotFound,
}

// route_llm_request's container branches: the container list there tests no model, so a router always takes the call
#[must_use]
pub const fn plan_container_route(
    input: &ContainerRouteInput<'_>,
    has_router: bool,
) -> ContainerRoute {
    if has_router {
        return ContainerRoute::Router;
    }
    if input.has_api_key_or_base || input.user_model.is_some() {
        return ContainerRoute::Direct;
    }
    ContainerRoute::NotFound
}

use super::{Mounted, Registration};
use betterlite_server_inference::route_inspection::{NestedApp, Route};
use betterlite_server_mcp::mcp::transport_handler::routes as subapp;
use betterlite_server_mcp::mcp_path_routes::{
    MCP_PATH, MCP_PROXY_PATH, NAMED_MCP_PATH, TOOLSET_MCP_PATH,
};

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/v1/mcp/oauth/authorize", "byok_authorize_get"),
    ("POST", "/v1/mcp/oauth/authorize", "byok_authorize_post"),
];

pub(super) fn register(catalog: &mut Mounted) {
    for (path, name) in [
        (MCP_PROXY_PATH, "proxy_mcp_route"),
        (MCP_PATH, "aggregate_mcp_route"),
        (TOOLSET_MCP_PATH, "toolset_mcp_route"),
        (NAMED_MCP_PATH, "dynamic_mcp_route"),
    ] {
        let methods = ["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"]
            .into_iter()
            .filter(|method| catalog.matches(method, path))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if !methods.is_empty() {
            catalog.routes.push(Route {
                path: Some(path.to_owned()),
                methods: Some(Some(methods)),
                name: Some(name.to_owned()),
                endpoint: Some(name.to_owned()),
                app: None,
            });
        }
    }
    let routes = mcp_app(catalog);
    if !routes.is_empty() {
        catalog.routes.push(Route {
            path: Some(MCP_PATH.to_owned()),
            methods: None,
            name: None,
            endpoint: None,
            app: Some(NestedApp {
                name: "mcp_app".to_owned(),
                routes,
            }),
        });
    }
}

fn mcp_app(catalog: &Mounted) -> Vec<Route> {
    let mut routes = Vec::new();
    for (method, path, name) in [
        ("GET", subapp::ENABLED_PATH, "get_mcp_server_enabled"),
        ("GET", subapp::SSE_PATH, "_LegacySseEndpoint"),
        ("GET", subapp::SSE_SLASH_PATH, "_LegacySseEndpoint"),
        ("POST", subapp::SSE_MESSAGES_PATH, "_LegacySseEndpoint"),
        (
            "POST",
            subapp::SSE_MESSAGES_SLASH_PATH,
            "_LegacySseEndpoint",
        ),
    ] {
        if catalog.matches(method, path) {
            routes.push(Route {
                path: Some(path.trim_start_matches(MCP_PATH).to_owned()),
                methods: Some(Some(vec![method.to_owned()])),
                name: Some(name.to_owned()),
                endpoint: Some(name.to_owned()),
                app: None,
            });
        }
    }
    for path in [subapp::MCP_ROOT_PATH, subapp::MCP_WILDCARD_PATH] {
        if catalog.matches("POST", path) {
            routes.push(Route {
                path: Some(path.trim_start_matches(MCP_PATH).to_owned()),
                methods: None,
                name: Some("handle_streamable_http_mcp".to_owned()),
                endpoint: Some("handle_streamable_http_mcp".to_owned()),
                app: None,
            });
        }
    }
    routes
}

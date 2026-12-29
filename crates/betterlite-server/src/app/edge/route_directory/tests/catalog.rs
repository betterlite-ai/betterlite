use std::collections::BTreeSet;
use std::slice::Iter;

use betterlite_server_spend::daily_activity_router::registered_paths;

use super::super::registration::{
    ADMIN, ADMIN_PUBLIC, AGENTS_PUBLIC, CHAT, EDGE_PUBLIC, EMBEDDINGS, HEALTH_PUBLIC, INFERENCE,
    INFERENCE_PUBLIC, LOGIN, MANAGEMENT, MANAGEMENT_PUBLIC, MCP_PUBLIC, MODEL_ROUTES, OUTSIDE_GATE,
    SCIM_ROUTER, SPEND, SPEND_PUBLIC, STUB_ROUTER_RUN_1, STUB_ROUTER_RUN_2, STUB_ROUTER_RUN_3,
    STUB_ROUTER_RUN_4,
};
use super::boot::Entry;

const DOCS_ROUTES: &[(&str, &str, &str)] = &[
    ("GET", "/", "swagger_ui_html"),
    ("GET", "/docs/oauth2-redirect", "swagger_ui_redirect"),
    ("GET", "/redoc", "redoc_html"),
    ("GET", "/openapi.json", "openapi"),
];

pub(super) fn check_inventory(entries: &[Entry]) {
    let mut remaining = entries.iter();
    assert_group(&mut remaining, MODEL_ROUTES);
    assert_group(&mut remaining, CHAT);
    assert_group(&mut remaining, EMBEDDINGS);
    assert_group(&mut remaining, STUB_ROUTER_RUN_1);
    assert_group(&mut remaining, STUB_ROUTER_RUN_2);
    assert_group(&mut remaining, STUB_ROUTER_RUN_3);
    assert_group(&mut remaining, STUB_ROUTER_RUN_4);
    assert_group(&mut remaining, SCIM_ROUTER);
    assert_group(&mut remaining, INFERENCE);
    let reports = registered_paths();
    let mut paths = BTreeSet::new();
    for _report in &reports {
        let entry = remaining.next().unwrap();
        assert_eq!(entry.methods, ["GET"]);
        assert!(entry.name.as_deref().unwrap().starts_with("get_"));
        assert!(!entry.endpoint.is_empty());
        assert!(paths.insert(entry.path.as_str()));
    }
    for report in &reports {
        assert!(paths.contains(report.path.as_str()), "{}", report.path);
    }
    assert_group(&mut remaining, SPEND);
    assert_group(&mut remaining, MANAGEMENT);
    assert_group(&mut remaining, ADMIN);
    assert_group(&mut remaining, &[("GET", "/routes", "get_routes")]);
    assert_group(&mut remaining, OUTSIDE_GATE);
    assert_group(&mut remaining, MCP_PUBLIC);
    assert_mcp(&mut remaining);
    assert_group(&mut remaining, INFERENCE_PUBLIC);
    assert_group(&mut remaining, AGENTS_PUBLIC);
    assert_group(&mut remaining, SPEND_PUBLIC);
    assert_group(&mut remaining, MANAGEMENT_PUBLIC);
    assert_group(&mut remaining, ADMIN_PUBLIC);
    assert_group(&mut remaining, HEALTH_PUBLIC);
    assert_group(&mut remaining, EDGE_PUBLIC);
    assert_group(&mut remaining, DOCS_ROUTES);
    assert_group(&mut remaining, LOGIN);
    assert_eq!(remaining.next(), None);
}

fn assert_group(entries: &mut Iter<'_, Entry>, registrations: &[(&str, &str, &str)]) {
    for &(method, path, endpoint) in registrations {
        if path == "/memory-usage" {
            continue;
        }
        let entry = entries.next().unwrap();
        assert_eq!(entry.path, path);
        assert_eq!(entry.methods, [method], "{path}");
        assert_eq!(entry.name.as_deref(), Some(endpoint), "{path}");
        assert_eq!(entry.endpoint, endpoint, "{path}");
    }
}

fn assert_mcp(entries: &mut Iter<'_, Entry>) {
    for (path, name) in [
        ("/mcp/proxy", "proxy_mcp_route"),
        ("/mcp", "aggregate_mcp_route"),
        ("/toolset/{toolset_name}/mcp", "toolset_mcp_route"),
        ("/{mcp_server_name}/mcp", "dynamic_mcp_route"),
    ] {
        let entry = entries.next().unwrap();
        assert_eq!(entry.path, path);
        assert_eq!(
            entry.methods,
            ["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD"]
        );
        assert_eq!(entry.endpoint, name);
        assert_eq!(entry.mounted_app, None);
    }
    assert_mcp_app(entries);
}

pub(super) fn assert_mcp_app(entries: &mut Iter<'_, Entry>) {
    let legacy = "_LegacySseEndpoint";
    for (path, methods, name) in [
        ("/mcp/enabled", &["GET"][..], "get_mcp_server_enabled"),
        ("/mcp/sse", &["GET", "HEAD"][..], legacy),
        ("/mcp/sse/", &["GET", "HEAD"][..], legacy),
        ("/mcp/sse/messages", &["POST"][..], legacy),
        ("/mcp/sse/messages/", &["POST"][..], legacy),
    ] {
        let entry = entries.next().unwrap();
        assert_eq!(entry.path, path);
        assert_eq!(entry.methods, methods, "{path}");
        assert_eq!(entry.name.as_deref(), Some(name));
        assert_eq!(entry.endpoint, name);
        assert_eq!(entry.mounted_app, Some(true));
    }
    for path in ["/mcp", "/mcp/mcp", "/mcp/{mcp_server_name}/mcp"] {
        let route = entries.next().unwrap();
        assert_eq!(route.path, path);
        assert_eq!(route.methods, ["GET", "POST"]);
        assert_eq!(route.name, None);
        assert_eq!(route.endpoint, "handle_streamable_http_mcp");
        assert_eq!(route.mounted_app, Some(true));
    }
}

#![cfg(test)]

use std::net::SocketAddr;

use axum::http::StatusCode;
use betterlite_mcp::server_utils::prefixes::compute_short_server_prefix;

use super::super::tests::support::{Fixture, SERVER_ONE, call, get_anonymous, with_peer};
use super::RegistryFeed;

const GATEWAY_MCP_URL: &str = "https://gateway.example.test/mcp";

#[tokio::test]
async fn the_registry_route_is_not_found_when_the_feature_is_off() {
    let fixture = Fixture::new().registry_disabled();
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(reply.text_detail(), "MCP registry is not enabled");
}

#[tokio::test]
async fn the_builtin_gateway_entry_comes_first() {
    let fixture = Fixture::new();
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    assert_eq!(reply.status(), StatusCode::OK);
    let feed: RegistryFeed = reply.json();
    assert_eq!(feed.servers.len(), 1);
    let entry = &feed.servers[0].server;
    assert_eq!(entry.name, "litellm-mcp-server");
    assert_eq!(entry.title, "litellm-mcp-server");
    assert_eq!(entry.description, "MCP Server for LiteLLM");
    assert_eq!(entry.version, "1.0.0");
    assert_eq!(entry.remotes.len(), 1);
    assert_eq!(entry.remotes[0].kind, "streamable-http");
    assert_eq!(entry.remotes[0].url, GATEWAY_MCP_URL);
}

#[tokio::test]
async fn a_config_server_mounts_under_its_prefix() {
    let fixture = Fixture::new().with_config_server(SERVER_ONE);
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let feed: RegistryFeed = reply.json();
    assert_eq!(feed.servers.len(), 2);
    let entry = &feed.servers[1].server;
    assert_eq!(entry.name, "test_weather");
    assert_eq!(entry.title, "test_weather");
    assert_eq!(entry.description, "test_weather");
    assert_eq!(
        entry.remotes[0].url,
        "https://gateway.example.test/test_weather/mcp"
    );
}

#[tokio::test]
async fn records_are_sorted_by_registry_name_with_alias_first() {
    let fixture = Fixture::new()
        .with_config_server(
            r#"{"server_id":"srv-a","name":"n-a","alias":"alpha","transport":"http"}"#,
        )
        .with_config_server(
            r#"{"server_id":"srv-b","name":"n-b","server_name":"Zeta","transport":"http"}"#,
        )
        .with_config_server(r#"{"server_id":"srv-c","name":"n-c","transport":"http"}"#);
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let feed: RegistryFeed = reply.json();
    let names: Vec<&str> = feed
        .servers
        .iter()
        .map(|item| item.server.name.as_str())
        .collect();
    assert_eq!(names, ["litellm-mcp-server", "Zeta", "alpha", "srv-c"]);
    assert_eq!(
        feed.servers[3].server.remotes[0].url,
        "https://gateway.example.test/srv-c/mcp"
    );
}

#[tokio::test]
async fn the_alias_wins_over_the_server_name() {
    let fixture = Fixture::new().with_config_server(
        r#"{"server_id":"srv-d","name":"n-d","alias":"first","server_name":"second","transport":"http"}"#,
    );
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let feed: RegistryFeed = reply.json();
    assert_eq!(feed.servers[1].server.name, "first");
    assert_eq!(
        feed.servers[1].server.remotes[0].url,
        "https://gateway.example.test/first/mcp"
    );
}

#[tokio::test]
async fn a_cached_short_prefix_is_advertised_when_short_prefixes_are_enabled() {
    let fixture = Fixture::new()
        .with_config_server(
            r#"{"server_id":"test-srv-1","name":"test_weather","server_name":"test_weather","alias":"test_weather","transport":"http","short_prefix":"Ab3"}"#,
        )
        .with_short_prefixes();
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let feed: RegistryFeed = reply.json();
    let entry = &feed.servers[1].server;
    assert_eq!(entry.name, "test_weather");
    assert_eq!(entry.remotes[0].url, "https://gateway.example.test/Ab3/mcp");
}

#[tokio::test]
async fn a_computed_short_prefix_is_advertised_when_none_is_cached() {
    let fixture = Fixture::new()
        .with_config_server(r#"{"server_id":"srv-short","name":"n-short","transport":"http"}"#)
        .with_short_prefixes();
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let feed: RegistryFeed = reply.json();
    let computed = compute_short_server_prefix("srv-short", 0).expect("the prefix computes");
    assert_eq!(
        feed.servers[1].server.remotes[0].url,
        format!("https://gateway.example.test/{computed}/mcp")
    );
}

#[tokio::test]
async fn short_prefixes_stay_off_by_default() {
    let fixture = Fixture::new().with_config_server(
        r#"{"server_id":"test-srv-1","name":"test_weather","alias":"test_weather","transport":"http","short_prefix":"Ab3"}"#,
    );
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let feed: RegistryFeed = reply.json();
    assert_eq!(
        feed.servers[1].server.remotes[0].url,
        "https://gateway.example.test/test_weather/mcp"
    );
}

#[tokio::test]
async fn a_server_without_a_prefix_is_skipped() {
    let fixture = Fixture::new()
        .with_config_server(r#"{"server_id":"","name":"empty-prefix","transport":"http"}"#);
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let feed: RegistryFeed = reply.json();
    assert_eq!(feed.servers.len(), 1);
    assert_eq!(feed.servers[0].server.name, "litellm-mcp-server");
}

#[tokio::test]
async fn a_private_server_needs_publication_or_an_internal_peer() {
    let private = r#"{"server_id":"hidden-srv","name":"hidden","server_name":"hidden","transport":"http","available_on_public_internet":false}"#;
    let anonymous = Fixture::new().with_config_server(private);
    let anonymous_reply = call(anonymous.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let anonymous_feed: RegistryFeed = anonymous_reply.json();
    assert_eq!(anonymous_feed.servers.len(), 1);

    let published = Fixture::new()
        .with_config_server(private)
        .publishing(&["hidden-srv"]);
    let published_reply = call(published.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let published_feed: RegistryFeed = published_reply.json();
    assert_eq!(published_feed.servers.len(), 2);
    assert_eq!(published_feed.servers[1].server.name, "hidden");

    let internal = Fixture::new().with_config_server(private);
    let address = SocketAddr::from(([10_u8, 0_u8, 0_u8, 7_u8], 4000_u16));
    let request = with_peer(get_anonymous("/v1/mcp/registry.json"), address);
    let internal_reply = call(internal.router(), request).await;
    let internal_feed: RegistryFeed = internal_reply.json();
    assert_eq!(internal_feed.servers.len(), 2);
}

#[tokio::test]
async fn a_trailing_slash_on_the_base_url_is_trimmed_once() {
    let mut fixture = Fixture::new();
    fixture.network.proxy_base_url = String::from("https://gateway.example.test/");
    let reply = call(fixture.router(), get_anonymous("/v1/mcp/registry.json")).await;
    let feed: RegistryFeed = reply.json();
    assert_eq!(feed.servers[0].server.remotes[0].url, GATEWAY_MCP_URL);
}

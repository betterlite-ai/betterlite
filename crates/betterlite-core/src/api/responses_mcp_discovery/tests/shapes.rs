use std::collections::BTreeMap;

use rstest::rstest;

use super::super::records::OpenAiDiscoveryResult;
use super::super::servers::{gateway_server_names, server_display_name};
use super::super::transform::{ToolTargetFormat, transform_mcp_tools};
use super::{
    FakeListing, FakePermissions, FakeRegistry, ServerKind, discover_input, discovery,
    fetched_described, gateway_tool, mcp_tool, server, strings, team_server, tool_names,
    unknown_server,
};

use crate::api::responses_mcp_selection::tools::McpToolConfig;

#[rstest]
#[case::server_name("weather")]
#[case::alias("team")]
#[case::name("unknown-srv")]
#[test]
fn display_names_chain_server_name_alias_name(#[case] expected: &str) {
    let servers = [server(ServerKind::Weather), team_server(), unknown_server()];
    let names: Vec<String> = servers.iter().map(server_display_name).collect();
    assert_eq!(names, strings(&["weather", "team", "unknown-srv"]));
    assert!(names.iter().any(|name| name == expected));
}

#[derive(Clone, Copy)]
enum UrlKind {
    Prefixed,
    Nested,
    TrailingSlash,
    ProxyRoot,
    OtherHost,
    BareProxy,
    Absent,
}

fn url_config(kind: UrlKind) -> McpToolConfig {
    match kind {
        UrlKind::Prefixed => mcp_tool("litellm_proxy/mcp/weather"),
        UrlKind::Nested => mcp_tool("litellm_proxy/mcp/a/b"),
        UrlKind::TrailingSlash => mcp_tool("litellm_proxy/mcp/weather/"),
        UrlKind::ProxyRoot => mcp_tool("litellm_proxy/mcp/"),
        UrlKind::OtherHost => mcp_tool("https://gw.example.com/mcp/weather"),
        UrlKind::BareProxy => mcp_tool("litellm_proxy"),
        UrlKind::Absent => McpToolConfig {
            server_url: None,
            ..mcp_tool("ignored")
        },
    }
}

#[rstest]
#[case::prefixed(UrlKind::Prefixed, &["weather"])]
#[case::nested(UrlKind::Nested, &["b"])]
#[case::trailing_slash(UrlKind::TrailingSlash, &[""])]
#[case::proxy_root(UrlKind::ProxyRoot, &[""])]
#[case::other_host(UrlKind::OtherHost, &[])]
#[case::bare_proxy(UrlKind::BareProxy, &[])]
#[case::absent(UrlKind::Absent, &[])]
#[test]
fn gateway_names_take_the_last_url_segment(#[case] kind: UrlKind, #[case] expected: &[&str]) {
    let tools = vec![url_config(kind)];
    assert_eq!(gateway_server_names(&tools), strings(expected));
}

#[test]
fn a_function_tool_with_the_prefix_is_still_a_gateway_name() {
    let tool = McpToolConfig {
        kind: Some("function".to_owned()),
        ..gateway_tool("weather")
    };
    assert_eq!(gateway_server_names(&[tool]), strings(&["weather"]));
}

#[test]
fn transforms_target_the_responses_and_chat_shapes() {
    let tools = vec![fetched_described("weather-forecast", "daily")];
    let responses = transform_mcp_tools(&tools, ToolTargetFormat::Responses);
    assert_eq!(
        serde_json::to_string(&responses[0]).unwrap(),
        r#"{"name":"weather-forecast","description":"daily","parameters":{"type":"object","properties":{},"additionalProperties":false},"strict":false,"type":"function"}"#
    );
    let chat = transform_mcp_tools(&tools, ToolTargetFormat::Chat);
    assert_eq!(
        serde_json::to_string(&chat[0]).unwrap(),
        r#"{"type":"function","function":{"name":"weather-forecast","description":"daily","parameters":{"type":"object","properties":{},"additionalProperties":false},"strict":false}}"#
    );
    assert_eq!(ToolTargetFormat::default(), ToolTargetFormat::Responses);
}

#[tokio::test]
async fn discover_to_openai_returns_responses_tools() {
    let service = discovery(
        FakeListing::new(true)
            .returning(vec![fetched_described("weather-forecast", "daily")])
            .allowing(vec![server(ServerKind::Weather)]),
        FakePermissions::allowing(BTreeMap::new()),
        FakeRegistry::new(vec![server(ServerKind::Weather)]),
    );
    let input = discover_input(
        r#"{"user_api_key_auth":"key-1"}"#,
        Vec::new(),
        vec![gateway_tool("weather")],
        None,
    );
    let result: OpenAiDiscoveryResult<String> = service.discover_to_openai(&input).await.unwrap();
    assert_eq!(
        tool_names(&result.discovery.tools),
        strings(&["weather-forecast"])
    );
    assert_eq!(result.openai_tools.len(), 1);
    assert_eq!(
        serde_json::to_string(&result.openai_tools[0]).unwrap(),
        r#"{"name":"weather-forecast","description":"daily","parameters":{"type":"object","properties":{},"additionalProperties":false},"strict":false,"type":"function"}"#
    );
}

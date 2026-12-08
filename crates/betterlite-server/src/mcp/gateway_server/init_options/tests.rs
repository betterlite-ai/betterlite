#![cfg(test)]

use betterlite_mcp::wire_compat::capabilities::policy::GatewayVersionPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::{HANDSHAKE_VERSIONS, SpecVersion};
use rmcp::model::{ErrorCode, InitializeRequestParams, ProtocolVersion};

use super::{
    InitOverrides, LITELLM_MCP_SERVER_NAME, LITELLM_MCP_SERVER_VERSION, information,
    initialize_result,
};

const INITIALIZE_JUNE: &str = concat!(
    r#"{"protocolVersion":"2025-06-18","capabilities":{},"#,
    r#""clientInfo":{"name":"test-client","version":"1.0.0"}}"#
);
const INITIALIZE_JULY: &str = concat!(
    r#"{"protocolVersion":"2026-07-28","capabilities":{},"#,
    r#""clientInfo":{"name":"test-client","version":"1.0.0"}}"#
);
const INITIALIZE_BAD_TOKEN: &str = concat!(
    r#"{"protocolVersion":"2025-11-25","capabilities":{},"#,
    r#""clientInfo":{"name":"test-client","version":"1.0.0"},"_meta":{"progressToken":1.5}}"#
);

fn policy(versions: &[SpecVersion]) -> GatewayVersionPolicy {
    GatewayVersionPolicy {
        versions: versions.to_vec(),
    }
}

fn params(encoded: &str) -> InitializeRequestParams {
    serde_json::from_str(encoded).expect("the initialize fixture parses")
}

#[test]
fn information_advertises_the_handshake_and_the_litellm_identity() {
    assert_eq!(LITELLM_MCP_SERVER_NAME, "litellm-mcp-server");
    assert_eq!(LITELLM_MCP_SERVER_VERSION, "1.0.0");
    let result = information(&InitOverrides::default());
    assert_eq!(
        result.protocol_version,
        ProtocolVersion::LATEST_WITH_INITIALIZE
    );
    assert_eq!(result.server_info.name, LITELLM_MCP_SERVER_NAME);
    assert_eq!(result.server_info.version, LITELLM_MCP_SERVER_VERSION);
    assert_eq!(result.instructions, None);
    let tools = result.capabilities.tools.expect("tools are advertised");
    assert_eq!(tools.list_changed, Some(false));
    let prompts = result.capabilities.prompts.expect("prompts are advertised");
    assert_eq!(prompts.list_changed, Some(false));
    let resources = result
        .capabilities
        .resources
        .expect("resources are advertised");
    assert_eq!(resources.subscribe, Some(false));
    assert_eq!(resources.list_changed, Some(false));
}

#[test]
fn information_applies_the_instructions_and_server_name_overrides() {
    let overrides = InitOverrides {
        instructions: Some(String::from("test instructions")),
        server_name: Some(String::from("test-server-name")),
        proxy_mode: false,
    };
    let result = information(&overrides);
    assert_eq!(result.instructions.as_deref(), Some("test instructions"));
    assert_eq!(result.server_info.name, "test-server-name");
    assert_eq!(result.server_info.version, LITELLM_MCP_SERVER_VERSION);
}

#[test]
fn information_drops_prompt_and_resource_capabilities_in_proxy_mode() {
    let overrides = InitOverrides {
        instructions: None,
        server_name: None,
        proxy_mode: true,
    };
    let result = information(&overrides);
    result.capabilities.tools.expect("tools stay advertised");
    assert!(result.capabilities.prompts.is_none());
    assert!(result.capabilities.resources.is_none());
}

#[test]
fn initialize_result_echoes_a_configured_handshake_revision() {
    let default = policy(&HANDSHAKE_VERSIONS);
    let result = initialize_result(
        &default,
        &params(INITIALIZE_JUNE),
        &InitOverrides::default(),
    )
    .expect("a configured revision is accepted");
    assert_eq!(result.protocol_version, ProtocolVersion::V_2025_06_18);
    assert_eq!(result.server_info.name, LITELLM_MCP_SERVER_NAME);
    assert_eq!(result.server_info.version, LITELLM_MCP_SERVER_VERSION);
    assert_eq!(result.instructions, None);
    result.capabilities.tools.expect("tools are advertised");
    result.capabilities.prompts.expect("prompts are advertised");
    result
        .capabilities
        .resources
        .expect("resources are advertised");
}

#[test]
fn initialize_result_applies_the_instructions_and_server_name_overrides() {
    let default = policy(&HANDSHAKE_VERSIONS);
    let overrides = InitOverrides {
        instructions: Some(String::from("test instructions")),
        server_name: Some(String::from("test-server-name")),
        proxy_mode: false,
    };
    let result = initialize_result(&default, &params(INITIALIZE_JUNE), &overrides)
        .expect("a configured revision is accepted");
    assert_eq!(result.instructions.as_deref(), Some("test instructions"));
    assert_eq!(result.server_info.name, "test-server-name");
    assert_eq!(result.server_info.version, LITELLM_MCP_SERVER_VERSION);
}

#[test]
fn initialize_result_answers_the_latest_handshake_for_a_newer_revision() {
    let default = policy(&HANDSHAKE_VERSIONS);
    let result = initialize_result(
        &default,
        &params(INITIALIZE_JULY),
        &InitOverrides::default(),
    )
    .expect("the newer revision maps to the newest handshake");
    assert_eq!(
        result.protocol_version,
        ProtocolVersion::LATEST_WITH_INITIALIZE
    );
}

#[test]
fn initialize_result_rejects_a_revision_outside_the_policy() {
    let configured = policy(&[SpecVersion::Nov2025]);
    let error = initialize_result(
        &configured,
        &params(INITIALIZE_JUNE),
        &InitOverrides::default(),
    )
    .expect_err("an unconfigured revision is refused");
    assert_eq!(error.code, ErrorCode::UNSUPPORTED_PROTOCOL_VERSION);
    assert_eq!(error.message, "Unsupported MCP protocol version");
    let data = error.data.expect("the refusal lists the versions");
    assert_eq!(
        serde_json::to_string(&data).expect("the data serializes"),
        r#"{"supported":["2025-11-25"]}"#
    );
}

#[test]
fn initialize_result_rejects_a_malformed_progress_token() {
    let default = policy(&HANDSHAKE_VERSIONS);
    let error = initialize_result(
        &default,
        &params(INITIALIZE_BAD_TOKEN),
        &InitOverrides::default(),
    )
    .expect_err("a float progress token is refused");
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(error.message, "Invalid request parameters");
    let data = error.data.expect("the invalid params data is empty text");
    assert_eq!(
        serde_json::to_string(&data).expect("the data serializes"),
        "\"\""
    );
}

#[test]
fn initialize_result_drops_prompt_and_resource_capabilities_in_proxy_mode() {
    let default = policy(&HANDSHAKE_VERSIONS);
    let overrides = InitOverrides {
        instructions: None,
        server_name: None,
        proxy_mode: true,
    };
    let result = initialize_result(&default, &params(INITIALIZE_JUNE), &overrides)
        .expect("a configured revision is accepted");
    result.capabilities.tools.expect("tools stay advertised");
    assert!(result.capabilities.prompts.is_none());
    assert!(result.capabilities.resources.is_none());
}

use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::capabilities::versions::ResultKind;
use rstest::rstest;

use super::fake::{self, Call, Fake, Forwarded, Script};
use crate::mcp::ops_gateway::dispatch::GatewayOperations;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::GatewayOperation;
use crate::mcp::ops_gateway::results::GatewayResult;

// A non-empty tools listing is what makes the advertised capabilities depend on the revision
fn one_tool_script() -> Script {
    Script {
        list_tools: Ok(AggregateToolListing {
            tools: vec![fake::tool("srv-echo", "Echo tool")],
            outcomes: Vec::new(),
        }),
        ..fake::script()
    }
}

#[tokio::test]
async fn discover_reports_the_capabilities_of_the_non_empty_listings() {
    let script = Script {
        list_tools: Ok(AggregateToolListing {
            tools: vec![fake::tool("srv-echo", "Echo tool")],
            outcomes: Vec::new(),
        }),
        prompts: vec![fake::prompt("greet")],
        templates: vec![fake::template("file:///{name}")],
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(GatewayOperation::Discover, &fake::context())
        .await
        .unwrap();
    let GatewayResult::Discover(discovery) = result else {
        panic!("expected a discovery result")
    };
    assert_eq!(
        discovery.supported_versions,
        vec!["2024-11-05".to_owned(), "2025-11-25".to_owned()]
    );
    assert!(discovery.capabilities.tools.is_some());
    assert!(discovery.capabilities.prompts.is_some());
    assert!(discovery.capabilities.resources.is_some());
    assert_eq!(discovery.result_type, ResultKind::Complete);
    assert_eq!(
        fake.calls(),
        vec![
            Call::ListTools {
                log_to_spendlogs: false,
                names: None,
                client_ip: None,
                proxy_mode: false,
                forwarded: Forwarded::default(),
            },
            Call::Discover {
                kind: "prompts",
                names: None,
                proxy_mode: false,
                forwarded: Forwarded::default(),
            },
            Call::Discover {
                kind: "resources",
                names: None,
                proxy_mode: false,
                forwarded: Forwarded::default(),
            },
            Call::Discover {
                kind: "templates",
                names: None,
                proxy_mode: false,
                forwarded: Forwarded::default(),
            },
        ]
    );
}

#[tokio::test]
async fn discover_reports_resources_from_a_resource_listing() {
    let script = Script {
        resources: vec![fake::resource("file:///one")],
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let result = operations
        .execute(GatewayOperation::Discover, &fake::context())
        .await
        .unwrap();
    let GatewayResult::Discover(discovery) = result else {
        panic!("expected a discovery result")
    };
    assert!(discovery.capabilities.resources.is_some());
    assert!(discovery.capabilities.tools.is_none());
    assert!(discovery.capabilities.prompts.is_none());
}

#[tokio::test]
async fn discover_reports_no_capabilities_without_a_configured_version() {
    let fake = Fake::new(Script::default());
    let operations = GatewayOperations::new(fake.clone(), Vec::new(), PrefixPolicy::default());
    let result = operations
        .execute(GatewayOperation::Discover, &fake::context())
        .await
        .unwrap();
    let GatewayResult::Discover(discovery) = result else {
        panic!("expected a discovery result")
    };
    assert!(discovery.supported_versions.is_empty());
    assert!(discovery.capabilities.tools.is_none());
    assert!(discovery.capabilities.prompts.is_none());
    assert!(discovery.capabilities.resources.is_none());
}

#[tokio::test]
async fn discover_in_proxy_mode_lists_only_the_proxy_tools() {
    let fake = Fake::new(Script::default());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.mcp_proxy_mode = true;
    let result = operations
        .execute(GatewayOperation::Discover, &context)
        .await
        .unwrap();
    let GatewayResult::Discover(discovery) = result else {
        panic!("expected a discovery result")
    };
    assert!(discovery.capabilities.tools.is_some());
    assert!(discovery.capabilities.prompts.is_none());
    assert!(discovery.capabilities.resources.is_none());
    assert_eq!(
        fake.calls(),
        vec![Call::ListTools {
            log_to_spendlogs: false,
            names: None,
            client_ip: None,
            proxy_mode: true,
            forwarded: Forwarded::default(),
        }]
    );
}

#[tokio::test]
async fn discover_turns_a_failed_tool_listing_into_the_protocol_error() {
    let script = Script {
        list_tools: Err(GatewayError::Http {
            status: 403,
            detail: serde_json::from_str(r#"{"error":"not allowed"}"#).unwrap(),
        }),
        ..fake::script()
    };
    let fake = Fake::new(script);
    let operations = fake::operations(&fake);
    let error = operations
        .execute(GatewayOperation::Discover, &fake::context())
        .await
        .unwrap_err();
    let GatewayError::Mcp { code, message } = error else {
        panic!("expected an MCP protocol error")
    };
    assert_eq!(code, -32600);
    assert_eq!(message, "not allowed");
}

#[tokio::test]
async fn discover_takes_an_absent_revision_from_the_latest_handshake_version() {
    let fake = Fake::new(one_tool_script());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.protocol_version = None;
    let result = operations
        .execute(GatewayOperation::Discover, &context)
        .await
        .unwrap();
    let GatewayResult::Discover(discovery) = result else {
        panic!("expected a discovery result")
    };
    assert!(discovery.capabilities.tools.is_some());
}

#[rstest]
#[case::empty("")]
#[case::future("2026-07-28")]
#[case::unknown("bogus")]
#[tokio::test]
async fn discover_uses_an_explicit_revision_as_given(#[case] protocol_version: &str) {
    let fake = Fake::new(one_tool_script());
    let operations = fake::operations(&fake);
    let mut context = fake::context();
    context.protocol_version = Some(protocol_version.to_owned());
    let result = operations
        .execute(GatewayOperation::Discover, &context)
        .await
        .unwrap();
    let GatewayResult::Discover(discovery) = result else {
        panic!("expected a discovery result")
    };
    assert!(discovery.capabilities.tools.is_none(), "{protocol_version}");
}

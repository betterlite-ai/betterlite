use std::collections::BTreeMap;

use betterlite_logging::logging_metadata::params::MetadataMap;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::sdk::tools::McpToolFilter;
use betterlite_openai::api::responses_objects::sdk::unions::McpAllowedToolsValue;
use rstest::rstest;

use super::super::records::{
    McpPermissionContext, ParentParams, ParentRequest, ResponsesMcpSelectionInput,
    SelectionSettings,
};
use super::super::selection::ResponsesMcpSelectionError;
use super::{
    FakeCatalog, FakePermissions, FakeRegistry, Selection, ServerKind, fetched, lookups, mcp_tool,
    reads, server, strings,
};

use crate::api::api_boundaries::{ApiLimitError, ApiLimits};

#[derive(Clone, Copy)]
enum CapField {
    Tools,
    Fetched,
    AllowedServers,
    ToolsetIds,
    McpServers,
    AllowedNames,
    FilterNames,
}

fn capped_input(field: CapField) -> ResponsesMcpSelectionInput {
    let proxy = mcp_tool("https://gw.example.com/mcp/weather");
    let mut input = ResponsesMcpSelectionInput {
        tools: vec![proxy.clone()],
        fetched_tools: vec![fetched("weather")],
        allowed_servers: strings(&["s"]),
        resolved_toolset_ids: strings(&["t"]),
        resolved_mcp_servers: strings(&["s"]),
        permission_context: None,
        parent_request: None,
    };
    match field {
        CapField::Tools => input.tools = vec![proxy.clone(), proxy],
        CapField::Fetched => input.fetched_tools = vec![fetched("a"), fetched("b")],
        CapField::AllowedServers => input.allowed_servers = strings(&["a", "b"]),
        CapField::ToolsetIds => input.resolved_toolset_ids = strings(&["a", "b"]),
        CapField::McpServers => input.resolved_mcp_servers = strings(&["a", "b"]),
        CapField::AllowedNames => {
            let mut config = mcp_tool("litellm_proxy");
            config.allowed_tools = Some(McpAllowedToolsValue::List(strings(&["a", "b"])));
            input.tools = vec![config];
        }
        CapField::FilterNames => {
            let mut config = mcp_tool("litellm_proxy");
            config.allowed_tools = Some(McpAllowedToolsValue::McpToolFilter(Box::new(
                McpToolFilter {
                    read_only: None,
                    tool_names: Some(strings(&["a", "b"])),
                    extra: BTreeMap::new(),
                },
            )));
            input.tools = vec![config];
        }
    }
    input
}

fn capped_selection(limits: ApiLimits) -> Selection {
    Selection {
        registry: FakeRegistry::new(vec![server(ServerKind::Weather)]),
        toolsets: FakeCatalog::new(true),
        permissions: FakePermissions::allowing(BTreeMap::new()),
        settings: SelectionSettings::default(),
        limits,
    }
}

#[rstest]
#[case::tools(CapField::Tools)]
#[case::fetched(CapField::Fetched)]
#[case::allowed_servers(CapField::AllowedServers)]
#[case::toolset_ids(CapField::ToolsetIds)]
#[case::mcp_servers(CapField::McpServers)]
#[case::allowed_names(CapField::AllowedNames)]
#[case::filter_names(CapField::FilterNames)]
#[tokio::test]
async fn collection_caps_reject_before_reading(#[case] field: CapField) {
    let service = capped_selection(ApiLimits {
        max_json_bytes: 1024 * 1024,
        max_event_bytes: 1024 * 1024,
        max_items: 1,
    });
    let error = service.select(&capped_input(field)).await.unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpSelectionError::Limit(ApiLimitError::TooManyItems {
            observed: 2,
            limit: 1
        })
    ));
    assert_eq!(reads(&service.registry), 0);
    assert_eq!(lookups(&service.toolsets), Vec::<String>::new());
}

#[tokio::test]
async fn an_oversized_request_tool_is_rejected() {
    let tool = mcp_tool("https://gw.example.com/mcp/weather");
    let size = serde_json::to_vec(&tool).unwrap().len();
    let limit = size.saturating_sub(1);
    let service = capped_selection(ApiLimits {
        max_json_bytes: limit,
        max_event_bytes: 1024,
        max_items: 1024,
    });
    let input = ResponsesMcpSelectionInput {
        tools: vec![tool],
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let error = service.select(&input).await.unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpSelectionError::Limit(ApiLimitError::JsonTooLarge {
            observed,
            limit: reported
        }) if observed == size && reported == limit
    ));
    assert_eq!(reads(&service.registry), 0);
}

#[tokio::test]
async fn an_oversized_fetched_tool_is_rejected() {
    let tool = fetched("weather");
    let size = serde_json::to_vec(&tool).unwrap().len();
    let service = capped_selection(ApiLimits {
        max_json_bytes: size.saturating_sub(1),
        max_event_bytes: 1024,
        max_items: 1024,
    });
    let input = ResponsesMcpSelectionInput {
        tools: Vec::new(),
        fetched_tools: vec![tool],
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let error = service.select(&input).await.unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpSelectionError::Limit(ApiLimitError::JsonTooLarge {
            observed,
            limit: reported
        }) if observed == size && reported == size.saturating_sub(1)
    ));
}

#[tokio::test]
async fn a_cumulative_payload_over_the_cap_is_rejected() {
    let config = mcp_tool("https://gw.example.com/mcp/weather");
    let tool = fetched("weather");
    let first = serde_json::to_vec(&config).unwrap().len();
    let total = first.saturating_add(serde_json::to_vec(&tool).unwrap().len());
    let cap = total.saturating_sub(1);
    let service = capped_selection(ApiLimits {
        max_json_bytes: cap,
        max_event_bytes: 1024,
        max_items: 1024,
    });
    let input = ResponsesMcpSelectionInput {
        tools: vec![config],
        fetched_tools: vec![tool],
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let error = service.select(&input).await.unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpSelectionError::Limit(ApiLimitError::JsonTooLarge {
            observed,
            limit: reported
        }) if observed == total && reported == cap
    ));
    assert_eq!(reads(&service.registry), 0);
}

#[tokio::test]
async fn a_payload_at_the_cap_is_accepted() {
    let tool = mcp_tool("litellm_proxy");
    let size = serde_json::to_vec(&tool).unwrap().len();
    let service = capped_selection(ApiLimits {
        max_json_bytes: size,
        max_event_bytes: 1024,
        max_items: 1024,
    });
    let input = ResponsesMcpSelectionInput {
        tools: vec![tool],
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: None,
        parent_request: None,
    };
    let result = service.select(&input).await.unwrap();
    assert_eq!(result.split.gateway_tools.len(), 1);
}

#[tokio::test]
async fn an_empty_input_fits_a_zero_cap() {
    let service = capped_selection(ApiLimits {
        max_json_bytes: 0,
        max_event_bytes: 0,
        max_items: 0,
    });
    let input = ResponsesMcpSelectionInput::default();
    let result = service.select(&input).await.unwrap();
    assert!(result.served.is_empty());
}

#[derive(Clone, Copy)]
enum ParentField {
    Metadata,
    LitellmMetadata,
    ParamsMetadata,
    Headers,
}

fn capped_parent(field: ParentField) -> (ResponsesMcpSelectionInput, usize) {
    let mut input = ResponsesMcpSelectionInput::default();
    let size = match field {
        ParentField::Metadata => {
            let metadata: MetadataMap = [("team".to_owned(), Json::Text("payments".to_owned()))]
                .into_iter()
                .collect();
            let size = serde_json::to_vec(&metadata).unwrap().len();
            input.parent_request = Some(ParentRequest {
                litellm_params: None,
                metadata: Some(metadata),
                litellm_metadata: None,
                proxy_server_request: None,
            });
            size
        }
        ParentField::LitellmMetadata => {
            let litellm_metadata: MetadataMap =
                [("team".to_owned(), Json::Text("payments".to_owned()))]
                    .into_iter()
                    .collect();
            let size = serde_json::to_vec(&litellm_metadata).unwrap().len();
            input.parent_request = Some(ParentRequest {
                litellm_params: None,
                metadata: None,
                litellm_metadata: Some(litellm_metadata),
                proxy_server_request: None,
            });
            size
        }
        ParentField::ParamsMetadata => {
            let metadata: MetadataMap = [("team".to_owned(), Json::Text("payments".to_owned()))]
                .into_iter()
                .collect();
            let size = serde_json::to_vec(&metadata).unwrap().len();
            input.parent_request = Some(ParentRequest {
                litellm_params: Some(ParentParams {
                    metadata: Some(metadata),
                    litellm_metadata: None,
                    proxy_server_request: None,
                }),
                metadata: None,
                litellm_metadata: None,
                proxy_server_request: None,
            });
            size
        }
        ParentField::Headers => {
            let request: ParentRequest = serde_json::from_str(
                r#"{"proxy_server_request":{"headers":{"user-agent":"sdk/1.2"}}}"#,
            )
            .unwrap();
            let size = serde_json::to_vec(
                request
                    .proxy_server_request
                    .as_ref()
                    .unwrap()
                    .headers
                    .as_ref()
                    .unwrap(),
            )
            .unwrap()
            .len();
            input.parent_request = Some(request);
            size
        }
    };
    (input, size)
}

#[rstest]
#[case::metadata(ParentField::Metadata)]
#[case::litellm_metadata(ParentField::LitellmMetadata)]
#[case::params_metadata(ParentField::ParamsMetadata)]
#[case::headers(ParentField::Headers)]
#[tokio::test]
async fn parent_payloads_are_capped(#[case] field: ParentField) {
    let (input, size) = capped_parent(field);
    let cap = size.saturating_sub(1);
    let service = capped_selection(ApiLimits {
        max_json_bytes: cap,
        max_event_bytes: 1024,
        max_items: 1024,
    });
    let error = service.select(&input).await.unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpSelectionError::Limit(ApiLimitError::JsonTooLarge {
            observed,
            limit: reported
        }) if observed == size && reported == cap
    ));
    assert_eq!(reads(&service.registry), 0);
}

#[derive(Clone, Copy)]
enum NameField {
    AllowedServers,
    ToolsetIds,
    McpServers,
}

fn capped_name(field: NameField) -> (ResponsesMcpSelectionInput, usize) {
    let name = "s".repeat(64);
    let size = serde_json::to_vec(&name).unwrap().len();
    let mut input = ResponsesMcpSelectionInput::default();
    match field {
        NameField::AllowedServers => input.allowed_servers = vec![name],
        NameField::ToolsetIds => input.resolved_toolset_ids = vec![name],
        NameField::McpServers => input.resolved_mcp_servers = vec![name],
    }
    (input, size)
}

#[rstest]
#[case::allowed_servers(NameField::AllowedServers)]
#[case::toolset_ids(NameField::ToolsetIds)]
#[case::mcp_servers(NameField::McpServers)]
#[tokio::test]
async fn oversized_name_lists_are_rejected(#[case] field: NameField) {
    let (input, size) = capped_name(field);
    let cap = size.saturating_sub(1);
    let service = capped_selection(ApiLimits {
        max_json_bytes: cap,
        max_event_bytes: 1024,
        max_items: 1024,
    });
    let error = service.select(&input).await.unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpSelectionError::Limit(ApiLimitError::JsonTooLarge {
            observed,
            limit: reported
        }) if observed == size && reported == cap
    ));
}

#[tokio::test]
async fn permission_context_bytes_are_capped() {
    let context = McpPermissionContext {
        object_permission: None,
        explicit_grants_only: false,
    };
    let size = serde_json::to_vec(&context).unwrap().len();
    let cap = size.saturating_sub(1);
    let service = capped_selection(ApiLimits {
        max_json_bytes: cap,
        max_event_bytes: 1024,
        max_items: 1024,
    });
    let input = ResponsesMcpSelectionInput {
        tools: Vec::new(),
        fetched_tools: Vec::new(),
        allowed_servers: Vec::new(),
        resolved_toolset_ids: Vec::new(),
        resolved_mcp_servers: Vec::new(),
        permission_context: Some(context),
        parent_request: None,
    };
    let error = service.select(&input).await.unwrap_err();
    assert!(matches!(
        error,
        ResponsesMcpSelectionError::Limit(ApiLimitError::JsonTooLarge {
            observed,
            limit: reported
        }) if observed == size && reported == cap
    ));
}

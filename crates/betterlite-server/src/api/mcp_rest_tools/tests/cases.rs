use std::collections::BTreeMap;
use std::future::Future;
use std::future::ready;
use std::sync::atomic::Ordering;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_db::mcp_stored_contracts::{JsonValue, PinnedMCPTool};
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use rstest::rstest;
use tower::ServiceExt as _;

use super::respond;
use crate::api::mcp_rest_tools::catalog::fetch_pinnable_tool_catalog;
use crate::api::mcp_rest_tools::ports::{FaultTag, ListFault};
use crate::api::mcp_rest_tools::{TOOLS_LIST_PATH, mount};
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::mcp::catalog_guard::guard::{GuardrailCallContext, GuardrailFailure, GuardrailHook};

use super::{
    AggregateView, Blocks, ErrorDetailView, FlagDetailView, ListView, ServeAll, TextDetailView,
    admin_auth, admin_search_auth, allow, alpha, beta, blocked, decode, deps, names, oauth_v1,
    outcome, pinned_server, pinned_view, plain_auth, request, request_with, restricted, schema,
    search_auth, state, tool, virtual_tool, with_auth_error, with_fault, with_tools,
};

#[tokio::test]
async fn enrichment_adds_server_id_and_alias() {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 200);
    let body: ListView = decode(&reply);
    assert_eq!(body.error, None);
    assert_eq!(body.message, "Successfully retrieved tools");
    let listing = body.tools.first().expect("one tool");
    assert_eq!(listing.name, "echo");
    assert_eq!(listing.description.as_deref(), Some("echo tool"));
    assert_eq!(listing.title, None);
    assert_eq!(listing.execution, None);
    assert_eq!(listing.output_schema, None);
    assert_eq!(
        listing.mcp_info.get("server_id"),
        Some(&JsonValue::String("s1".to_owned()))
    );
    assert_eq!(
        listing.mcp_info.get("alias"),
        Some(&JsonValue::String("al".to_owned()))
    );
    assert_eq!(
        listing.mcp_info.get("server_name"),
        Some(&JsonValue::String("alpha".to_owned()))
    );
}

#[tokio::test]
async fn enrichment_keeps_a_missing_alias_as_null() {
    let ports = allow(with_tools(deps(), "s2", vec![tool("ping")]), &["s2"]);
    let state = state(ports, vec![beta()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s2"))).await;
    let body: ListView = decode(&reply);
    let listing = body.tools.first().expect("one tool");
    assert_eq!(listing.mcp_info.get("alias"), Some(&JsonValue::Null));
}

#[rstest]
#[case("s1")]
#[case("alpha")]
#[case("al")]
#[tokio::test]
async fn single_server_resolution_accepts_id_name_and_alias(#[case] requested: &str) {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let query = format!("server_id={requested}");
    let reply = respond(&state, &plain_auth(), request(Some(&query))).await;
    assert_eq!(reply.status, 200, "{requested}");
    let body: ListView = decode(&reply);
    assert_eq!(body.error, None, "{requested}");
    assert_eq!(names(&body.tools), vec!["echo"], "{requested}");
}

#[tokio::test]
async fn mcp_server_name_selects_the_single_server() {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("mcp_server_name=al"))).await;
    assert_eq!(reply.status, 200);
    let body: ListView = decode(&reply);
    assert_eq!(body.error, None);
    assert_eq!(names(&body.tools), vec!["echo"]);
}

#[tokio::test]
async fn allowed_but_missing_server_returns_the_200_error_dict() {
    let ports = allow(deps(), &["ghost"]);
    let mut state = state(ports, Vec::new(), ServeAll);
    // An untrusted forwarded chain with no direct peer resolves the client IP to None, which is
    // the state where LiteLLM's IP filter keeps an allowed id the registry no longer holds.
    state.network.use_x_forwarded_for = true;
    state.network.mcp_trusted_proxy_ranges = Some(vec!["10.0.0.0/8".to_owned()]);
    let headers: [(&[u8], &[u8]); 1] = [(b"x-forwarded-for", b"203.0.113.7")];
    let reply = respond(
        &state,
        &plain_auth(),
        request_with(Some("server_id=ghost"), &headers, None),
    )
    .await;
    assert_eq!(reply.status, 200);
    let body: ListView = decode(&reply);
    assert_eq!(body.error.as_deref(), Some("server_not_found"));
    assert_eq!(body.message, "Server with id ghost not found");
}

#[tokio::test]
async fn unknown_single_server_is_access_denied() {
    let state = state(deps(), vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=nope"))).await;
    assert_eq!(reply.status, 403);
    let detail: ErrorDetailView = decode(&reply);
    assert_eq!(detail.detail.error, "access_denied");
    assert_eq!(
        detail.detail.message,
        "The key is not allowed to access server nope"
    );
}

#[tokio::test]
async fn ip_restricted_single_server_is_403_ip_filtering() {
    let ports = allow(with_tools(deps(), "s3", vec![tool("echo")]), &["s3"]);
    let state = state(ports, vec![restricted()], ServeAll);
    let reply = respond(
        &state,
        &plain_auth(),
        request_with(Some("server_id=s3"), &[], Some("8.8.8.8")),
    )
    .await;
    assert_eq!(reply.status, 403);
    let detail: ErrorDetailView = decode(&reply);
    assert_eq!(detail.detail.error, "ip_filtering");
    assert!(
        detail
            .detail
            .message
            .contains("MCP server 's3' is not accessible from your IP address (8.8.8.8)")
    );
    assert!(
        detail
            .detail
            .message
            .contains("available_on_public_internet: true")
    );
}

#[tokio::test]
async fn single_timeout_fault_is_504() {
    let fault = ListFault {
        tag: FaultTag::Timeout,
        status_code: None,
    };
    let ports = allow(with_fault(deps(), "s1", fault), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 504);
    let detail: ErrorDetailView = decode(&reply);
    assert_eq!(detail.detail.error, "timeout");
    assert_eq!(detail.detail.message, "Failed to list tools from server al");
}

#[tokio::test]
async fn single_unreachable_fault_is_502() {
    let fault = ListFault {
        tag: FaultTag::Unreachable,
        status_code: None,
    };
    let ports = allow(with_fault(deps(), "s1", fault), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 502);
    let detail: ErrorDetailView = decode(&reply);
    assert_eq!(detail.detail.error, "unreachable");
}

#[tokio::test]
async fn single_internal_fault_is_500() {
    let fault = ListFault {
        tag: FaultTag::Internal,
        status_code: Some(500),
    };
    let ports = allow(with_fault(deps(), "s1", fault), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 500);
    let detail: ErrorDetailView = decode(&reply);
    assert_eq!(detail.detail.error, "internal");
}

#[tokio::test]
async fn single_forbidden_fault_is_403() {
    let fault = ListFault {
        tag: FaultTag::Forbidden,
        status_code: None,
    };
    let ports = allow(with_fault(deps(), "s1", fault), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 403);
}

#[tokio::test]
async fn single_auth_required_fault_defaults_to_401() {
    let fault = ListFault {
        tag: FaultTag::AuthRequired,
        status_code: None,
    };
    let ports = allow(with_fault(deps(), "s1", fault), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 401);
}

#[tokio::test]
async fn single_upstream_401_carries_the_challenge() {
    let ports = allow(with_auth_error(deps(), "s1", 401), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let mut list_request = request(Some("server_id=s1"));
    list_request.base_url = Some("https://proxy.example");
    let reply = respond(&state, &plain_auth(), list_request).await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        reply.headers.get("www-authenticate").map(String::as_str),
        Some(
            "Bearer resource_metadata=\"https://proxy.example/.well-known/oauth-protected-resource/mcp/alpha\""
        )
    );
    let detail: TextDetailView = decode(&reply);
    assert_eq!(detail.detail, "Unauthorized");
}

#[tokio::test]
async fn single_upstream_403_is_forbidden_without_a_challenge() {
    let ports = allow(with_auth_error(deps(), "s1", 403), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 403);
    assert!(reply.headers.is_empty());
    let detail: TextDetailView = decode(&reply);
    assert_eq!(detail.detail, "Forbidden");
}

#[tokio::test]
async fn single_filter_failure_returns_200_server_error() {
    let mut ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    ports.permission_failure = Some("permission lookup failed".to_owned());
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 200);
    let body: ListView = decode(&reply);
    assert_eq!(body.error.as_deref(), Some("server_error"));
    assert_eq!(
        body.message,
        "Failed to get tools from server alpha: permission lookup failed"
    );
}

#[tokio::test]
async fn runtime_listing_applies_the_allowlist_and_permission_gates() {
    let tools = vec![tool("kept"), tool("blocked"), tool("denied")];
    let ports = allow(with_tools(deps(), "s1", tools), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    let body: ListView = decode(&reply);
    assert_eq!(names(&body.tools), vec!["kept"]);
    assert_eq!(state.ports.filter_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn admin_include_disabled_tools_skips_both_gates() {
    let tools = vec![tool("kept"), tool("blocked"), tool("denied")];
    let ports = allow(with_tools(deps(), "s1", tools), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(
        &state,
        &admin_auth(),
        request(Some("server_id=s1&include_disabled_tools=true")),
    )
    .await;
    let body: ListView = decode(&reply);
    assert_eq!(names(&body.tools), vec!["kept", "blocked", "denied"]);
    assert_eq!(state.ports.filter_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn non_admin_include_disabled_tools_keeps_both_gates() {
    let tools = vec![tool("kept"), tool("blocked"), tool("denied")];
    let ports = allow(with_tools(deps(), "s1", tools), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(
        &state,
        &plain_auth(),
        request(Some("server_id=s1&include_disabled_tools=true")),
    )
    .await;
    let body: ListView = decode(&reply);
    assert_eq!(names(&body.tools), vec!["kept"]);
    assert_eq!(state.ports.filter_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn disallowed_client_is_rejected_before_toolset_resolution() {
    let mut ports = deps();
    ports.reject = Some(RestAccessError::Http {
        status: 403,
        detail: RestDetail::ErrorMessage {
            error: "mcp_client_forbidden".to_owned(),
            message: "The client is not allowed".to_owned(),
        },
    });
    let state = state(ports, vec![], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("toolset_name=missing"))).await;
    assert_eq!(reply.status, 403);
    let detail: ErrorDetailView = decode(&reply);
    assert_eq!(detail.detail.error, "mcp_client_forbidden");
}

#[tokio::test]
async fn duplicate_authorization_headers_are_400() {
    let state = state(deps(), vec![], ServeAll);
    let headers: [(&[u8], &[u8]); 2] = [
        (b"authorization", b"Bearer one"),
        (b"authorization", b"Bearer two"),
    ];
    let reply = respond(&state, &plain_auth(), request_with(None, &headers, None)).await;
    assert_eq!(reply.status, 400);
    let detail: TextDetailView = decode(&reply);
    assert_eq!(
        detail.detail,
        "Multiple Authorization headers are not allowed"
    );
}

#[tokio::test]
async fn missing_toolset_returns_404_text() {
    let state = state(allow(deps(), &[]), vec![], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("toolset_name=missing"))).await;
    assert_eq!(reply.status, 404);
    let detail: TextDetailView = decode(&reply);
    assert_eq!(detail.detail, "Toolset 'missing' not found");
}

#[tokio::test]
async fn resolved_toolset_call_proceeds_to_listing() {
    let mut ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    ports.toolset = Some("t1".to_owned());
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("toolset_name=t1"))).await;
    assert_eq!(reply.status, 200);
    let body: ListView = decode(&reply);
    assert_eq!(body.error, None);
    assert_eq!(names(&body.tools), vec!["echo"]);
}

#[tokio::test]
async fn invalid_include_disabled_flag_is_422_bool_parsing() {
    let state = state(deps(), vec![], ServeAll);
    let reply = respond(
        &state,
        &plain_auth(),
        request(Some("include_disabled_tools=maybe")),
    )
    .await;
    assert_eq!(reply.status, 422);
    let detail: FlagDetailView = decode(&reply);
    let issue = detail.detail.first().expect("one issue");
    assert_eq!(issue.loc, vec!["query", "include_disabled_tools"]);
    assert_eq!(issue.msg, "not a boolean");
    assert_eq!(issue.issue_type, "bool_parsing");
}

#[tokio::test]
async fn search_enabled_callers_see_virtual_tool_definitions() {
    let mut ports = allow(deps(), &["s1"]);
    ports.virtual_tools = vec![virtual_tool("search_tools")];
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &search_auth(), request(None)).await;
    assert_eq!(reply.status, 200);
    let body: ListView = decode(&reply);
    assert_eq!(body.error, None);
    assert_eq!(names(&body.tools), vec!["search_tools"]);
    assert_eq!(
        body.tools
            .first()
            .expect("virtual tool")
            .description
            .as_deref(),
        Some("virtual")
    );
}

#[tokio::test]
async fn server_id_prevents_the_virtual_branch() {
    let mut ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    ports.virtual_tools = vec![virtual_tool("search_tools")];
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &search_auth(), request(Some("server_id=s1"))).await;
    let body: ListView = decode(&reply);
    assert_eq!(names(&body.tools), vec!["echo"]);
}

#[tokio::test]
async fn toolset_name_prevents_the_virtual_branch() {
    let mut ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    ports.virtual_tools = vec![virtual_tool("search_tools")];
    ports.toolset = Some("t1".to_owned());
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &search_auth(), request(Some("toolset_name=t1"))).await;
    let body: ListView = decode(&reply);
    assert_eq!(names(&body.tools), vec!["echo"]);
}

#[tokio::test]
async fn admin_include_disabled_prevents_the_virtual_branch() {
    let mut ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    ports.virtual_tools = vec![virtual_tool("search_tools")];
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(
        &state,
        &admin_search_auth(),
        request(Some("include_disabled_tools=true")),
    )
    .await;
    let body: ListView = decode(&reply);
    assert_eq!(names(&body.tools), vec!["echo"]);
}

#[tokio::test]
async fn empty_server_id_falls_back_to_the_aggregate() {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(
        &state,
        &plain_auth(),
        request(Some("server_id=&mcp_server_name=al")),
    )
    .await;
    assert_eq!(reply.status, 200);
    let body: AggregateView = decode(&reply);
    assert_eq!(body.error, None);
    assert_eq!(names(&body.tools), vec!["echo"]);
    let fields = outcome(&body.server_outcomes, "al");
    assert_eq!(fields.status, "ok");
    assert_eq!(fields.tool_count, Some(1));
}

#[tokio::test]
async fn aggregate_success_tracks_every_server_outcome() {
    let tools = vec![tool("echo")];
    let ping = vec![tool("ping")];
    let ports = allow(
        with_tools(with_tools(deps(), "s1", tools), "s2", ping),
        &["s1", "s2"],
    );
    let state = state(ports, vec![alpha(), beta()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(None)).await;
    assert_eq!(reply.status, 200);
    let body: AggregateView = decode(&reply);
    assert_eq!(body.error, None);
    assert_eq!(body.message, "Successfully retrieved tools");
    assert_eq!(names(&body.tools), vec!["echo", "ping"]);
    assert_eq!(body.server_outcomes.len(), 2);
    let alpha_outcome = outcome(&body.server_outcomes, "al");
    assert_eq!(alpha_outcome.status, "ok");
    assert_eq!(alpha_outcome.tool_count, Some(1));
    let beta_outcome = outcome(&body.server_outcomes, "beta");
    assert_eq!(beta_outcome.status, "ok");
    assert_eq!(beta_outcome.tool_count, Some(1));
}

#[tokio::test]
async fn aggregate_partial_failure_only_without_surviving_tools() {
    let ports = allow(
        with_fault(
            with_fault(
                deps(),
                "s1",
                ListFault {
                    tag: FaultTag::Timeout,
                    status_code: None,
                },
            ),
            "s2",
            ListFault {
                tag: FaultTag::Unreachable,
                status_code: None,
            },
        ),
        &["s1", "s2"],
    );
    let state = state(ports, vec![alpha(), beta()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(None)).await;
    assert_eq!(reply.status, 200);
    let body: AggregateView = decode(&reply);
    assert_eq!(body.error.as_deref(), Some("partial_failure"));
    assert_eq!(
        body.message,
        "Failed to get tools from servers: al: timeout; beta: unreachable"
    );
    assert!(body.tools.is_empty());
    let alpha_outcome = outcome(&body.server_outcomes, "al");
    assert_eq!(alpha_outcome.status, "timeout");
    assert_eq!(alpha_outcome.http_status, None);
    let beta_outcome = outcome(&body.server_outcomes, "beta");
    assert_eq!(beta_outcome.status, "unreachable");
    assert_eq!(beta_outcome.http_status, None);
}

#[tokio::test]
async fn aggregate_surviving_tools_keep_the_error_empty() {
    let ports = allow(
        with_fault(
            with_tools(deps(), "s2", vec![tool("ping")]),
            "s1",
            ListFault {
                tag: FaultTag::Timeout,
                status_code: None,
            },
        ),
        &["s1", "s2"],
    );
    let state = state(ports, vec![alpha(), beta()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(None)).await;
    let body: AggregateView = decode(&reply);
    assert_eq!(body.error, None);
    assert_eq!(body.message, "Successfully retrieved tools");
    assert_eq!(names(&body.tools), vec!["ping"]);
}

#[tokio::test]
async fn aggregate_an_empty_success_does_not_count_as_a_surviving_tool() {
    let ports = allow(
        with_fault(
            with_tools(deps(), "s2", Vec::new()),
            "s1",
            ListFault {
                tag: FaultTag::Timeout,
                status_code: None,
            },
        ),
        &["s1", "s2"],
    );
    let state = state(ports, vec![alpha(), beta()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(None)).await;
    let body: AggregateView = decode(&reply);
    assert_eq!(body.error.as_deref(), Some("partial_failure"));
    let beta_outcome = outcome(&body.server_outcomes, "beta");
    assert_eq!(beta_outcome.status, "ok");
    assert_eq!(beta_outcome.tool_count, Some(0));
}

#[tokio::test]
async fn aggregate_outcome_wire_values_carry_an_optional_http_status() {
    let ports = allow(
        with_fault(
            deps(),
            "s1",
            ListFault {
                tag: FaultTag::Forbidden,
                status_code: Some(429),
            },
        ),
        &["s1"],
    );
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(None)).await;
    let body: AggregateView = decode(&reply);
    let alpha_outcome = outcome(&body.server_outcomes, "al");
    assert_eq!(alpha_outcome.status, "forbidden");
    assert_eq!(alpha_outcome.http_status, Some(429));
}

#[tokio::test]
async fn aggregate_omits_http_status_when_the_fault_has_none() {
    let ports = allow(
        with_fault(
            deps(),
            "s1",
            ListFault {
                tag: FaultTag::Internal,
                status_code: None,
            },
        ),
        &["s1"],
    );
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(None)).await;
    assert!(!reply.body.contains("http_status"));
    let body: AggregateView = decode(&reply);
    let alpha_outcome = outcome(&body.server_outcomes, "al");
    assert_eq!(alpha_outcome.status, "internal");
    assert_eq!(alpha_outcome.http_status, None);
}

#[tokio::test]
async fn aggregate_filter_failure_is_an_internal_fault() {
    let mut ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    ports.permission_failure = Some("permission lookup failed".to_owned());
    let state = state(ports, vec![alpha()], ServeAll);
    let reply = respond(&state, &plain_auth(), request(None)).await;
    let body: AggregateView = decode(&reply);
    assert_eq!(body.error.as_deref(), Some("partial_failure"));
    let alpha_outcome = outcome(&body.server_outcomes, "al");
    assert_eq!(alpha_outcome.status, "internal");
    assert_eq!(alpha_outcome.http_status, None);
}

#[tokio::test]
async fn aggregate_ip_blocked_servers_keep_the_legacy_error_dict() {
    let ports = allow(deps(), &["s3"]);
    let state = state(ports, vec![restricted()], ServeAll);
    let reply = respond(
        &state,
        &plain_auth(),
        request_with(None, &[], Some("8.8.8.8")),
    )
    .await;
    assert_eq!(reply.status, 200);
    let body: ListView = decode(&reply);
    assert_eq!(body.error.as_deref(), Some("unexpected_error"));
    assert!(body.message.contains("ip_filtering"));
    assert!(body.message.contains(
        "No MCP tools are available for your IP address (8.8.8.8). 1 server(s) are restricted"
    ));
}

#[tokio::test]
async fn aggregate_without_allowed_servers_is_access_denied() {
    let state = state(allow(deps(), &[]), vec![], ServeAll);
    let reply = respond(&state, &plain_auth(), request(None)).await;
    assert_eq!(reply.status, 200);
    let body: ListView = decode(&reply);
    assert_eq!(body.error.as_deref(), Some("unexpected_error"));
    assert_eq!(
        body.message,
        "An unexpected error occurred: {\"error\":\"access_denied\",\"message\":\"The key is not allowed to access any MCP servers.\"}"
    );
}

#[tokio::test]
async fn oauth_prefetch_runs_only_for_v1_oauth2_servers() {
    let ports = allow(with_tools(deps(), "s4", vec![tool("echo")]), &["s4"]);
    let state = state(ports, vec![oauth_v1()], ServeAll);
    let _reply = respond(&state, &plain_auth(), request(None)).await;
    assert_eq!(state.ports.credential_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn oauth_prefetch_is_skipped_without_oauth_servers() {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let _reply = respond(&state, &plain_auth(), request(None)).await;
    assert_eq!(state.ports.credential_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn listing_fetches_with_guardrails_enabled() {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let _reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(state.ports.guardrail_fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shared_mcp_auth_header_reaches_the_upstream_fetch() {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let headers: [(&[u8], &[u8]); 1] = [(b"x-mcp-auth", b"token")];
    let reply = respond(
        &state,
        &plain_auth(),
        request_with(Some("server_id=s1"), &headers, None),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(state.ports.shared_auth.load(Ordering::SeqCst), 1);
    assert_eq!(state.ports.per_server_auth.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn per_server_mcp_auth_header_reaches_the_upstream_fetch() {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let state = state(ports, vec![alpha()], ServeAll);
    let headers: [(&[u8], &[u8]); 1] = [(b"x-mcp-al-authorization", b"Bearer upstream")];
    let reply = respond(
        &state,
        &plain_auth(),
        request_with(Some("server_id=s1"), &headers, None),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(state.ports.per_server_auth.load(Ordering::SeqCst), 1);
    assert_eq!(state.ports.shared_auth.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pinnable_catalog_clears_pins_and_overrides_and_keeps_live_tools() {
    let ports = with_tools(deps(), "s1", vec![tool("echo")]);
    let state = state(ports, Vec::new(), ServeAll);
    let catalog: BTreeMap<String, PinnedMCPTool> =
        fetch_pinnable_tool_catalog(&state, &pinned_server(), request(None), &plain_auth())
            .await
            .expect("catalog");
    assert_eq!(state.ports.cleared_fetches.load(Ordering::SeqCst), 1);
    assert_eq!(state.ports.guardrail_fetches.load(Ordering::SeqCst), 0);
    assert_eq!(state.ports.filter_calls.load(Ordering::SeqCst), 0);
    let pinned = pinned_view(catalog.get("echo").expect("pinned echo"));
    assert_eq!(pinned.description, "echo tool");
    assert_eq!(pinned.input_schema, schema());
}

#[tokio::test]
async fn pinnable_catalog_drops_tools_the_scan_blocks() {
    let ports = with_tools(deps(), "s1", vec![tool("echo"), tool("bad")]);
    let state = state(
        ports,
        Vec::new(),
        Blocks {
            name: Some("bad".to_owned()),
            description: None,
        },
    );
    let catalog: BTreeMap<String, PinnedMCPTool> =
        fetch_pinnable_tool_catalog(&state, &alpha(), request(None), &plain_auth())
            .await
            .expect("catalog");
    assert_eq!(catalog.keys().collect::<Vec<_>>(), vec!["echo"]);
}

#[tokio::test]
async fn pinnable_catalog_scans_the_overridden_description_view() {
    let ports = with_tools(deps(), "s1", vec![tool("echo")]);
    let state = state(
        ports,
        Vec::new(),
        Blocks {
            name: None,
            description: Some("overridden".to_owned()),
        },
    );
    let catalog: BTreeMap<String, PinnedMCPTool> =
        fetch_pinnable_tool_catalog(&state, &pinned_server(), request(None), &plain_auth())
            .await
            .expect("catalog");
    assert!(catalog.is_empty());
}

struct CallerCheck;

impl GuardrailHook for CallerCheck {
    fn pre_call_hook(
        &self,
        context: GuardrailCallContext<'_>,
    ) -> impl Future<Output = Result<Option<BTreeMap<String, JsonValue>>, GuardrailFailure>> + Send
    {
        let outcome = match context.caller {
            Some(caller) if caller.user_id.as_deref() == Some("u1") => Ok(None),
            Some(_) | None => Err(blocked()),
        };
        ready(outcome)
    }
}

#[tokio::test]
async fn mounted_route_lists_tools_through_the_http_handler() {
    let ports = allow(with_tools(deps(), "s1", vec![tool("echo")]), &["s1"]);
    let router = mount(state(ports, vec![alpha()], ServeAll));
    let request = Request::builder()
        .uri(TOOLS_LIST_PATH)
        .extension(master_caller())
        .body(Body::empty())
        .expect("request");
    let response = router.oneshot(request).await.expect("router response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    let listing: ListView = serde_json::from_slice(&body).expect("list body");
    assert_eq!(names(&listing.tools), vec!["echo"]);
}

#[tokio::test]
async fn acting_error_with_a_server_id_relays_its_status() {
    let mut ports = deps();
    ports.acting_error = Some(RestAccessError::Http {
        status: 403,
        detail: RestDetail::Text("acting denied".to_owned()),
    });
    let state = state(ports, Vec::new(), ServeAll);
    let reply = respond(&state, &plain_auth(), request(Some("server_id=s1"))).await;
    assert_eq!(reply.status, 403);
    let detail: TextDetailView = decode(&reply);
    assert_eq!(detail.detail, "acting denied");
}

#[tokio::test]
async fn pinnable_catalog_scan_sees_the_caller_identity() {
    let ports = with_tools(deps(), "s1", vec![tool("echo")]);
    let state = state(ports, Vec::new(), CallerCheck);
    let catalog: BTreeMap<String, PinnedMCPTool> =
        fetch_pinnable_tool_catalog(&state, &alpha(), request(None), &plain_auth())
            .await
            .expect("catalog");
    assert_eq!(catalog.keys().collect::<Vec<_>>(), vec!["echo"]);
}

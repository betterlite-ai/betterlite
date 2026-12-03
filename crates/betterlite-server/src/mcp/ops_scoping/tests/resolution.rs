#![cfg(test)]

mod fixtures;

use super::super::denial::{Denial, denied_access};
use super::super::filter_servers;
use super::super::resolution::{ScopeError, ScopeRequest, allowed_servers, reachable_servers};
use super::server;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::allowed_union::{ServerUnion, UnionError, UnionSettings};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::OAuth2Flow;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use fixtures::Fake;
use rstest::rstest;
use std::future::ready;
use std::io::Error;

#[tokio::test]
async fn scope_order_and_precedence() {
    let first = server();
    let mut second = first.clone();
    second.fields.server_id = "second".to_owned();
    let mut third = first.clone();
    third.fields.server_id = "third".to_owned();
    let result = filter_servers(
        Some(&["my-server".to_owned(), "group".to_owned()]),
        vec![first.clone(), second.clone(), third.clone()],
        &PrefixPolicy::default(),
        |name| {
            assert_eq!(name, "group");
            ready(Ok::<_, Error>(vec![
                "third".to_owned(),
                "id".to_owned(),
                "second".to_owned(),
            ]))
        },
    )
    .await;
    assert_eq!(result, vec![first, third, second]);
}

#[test]
fn reachable_filters_and_infers() {
    let private = serde_json::from_str(r#"{"server_id":"private","name":"private","transport":"http","available_on_public_internet":false}"#).unwrap();
    let oauth = serde_json::from_str(r#"{"server_id":"oauth","name":"oauth","transport":"http","auth_type":"oauth2","token_url":"https://token.example","client_id":"client","client_secret":"test-secret"}"#).unwrap();
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![server(), private, oauth],
        Vec::new(),
    );
    let ids = ["missing", "private", "id", "oauth"].map(str::to_owned);
    let reachable = reachable_servers(&registry, &ids, Some("8.8.8.8"));
    assert_eq!(
        reachable
            .iter()
            .map(|record| record.fields.server_id.as_str())
            .collect::<Vec<_>>(),
        vec!["id", "oauth"]
    );
    assert_eq!(
        reachable.last().unwrap().fields.oauth2_flow,
        Some(OAuth2Flow::ClientCredentials)
    );
    assert_eq!(reachable_servers(&registry, &ids, None).len(), 3);
}

#[rstest]
#[case::success(false)]
#[case::failure(true)]
#[tokio::test]
async fn allowed_calls_union(#[case] fail: bool) {
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![server()],
        Vec::new(),
    );
    let union = ServerUnion {
        settings: UnionSettings::default(),
        registry: &registry,
        reads: Fake { fail },
        grants: Fake { fail },
        cache: Fake { fail },
    };
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"user_id":"u","object_permission":{"object_permission_id":"permission","mcp_servers":["id"]}}"#)
            .unwrap(),
    ))
    .unwrap();
    let policy = PrefixPolicy::default();
    let names = ["id".to_owned()];
    let request = ScopeRequest {
        names: Some(&names),
        client_ip: None,
        policy: &policy,
    };
    let result = allowed_servers(&union, Some(&auth), &request, |_| {
        ready(Ok::<_, Error>(Vec::new()))
    })
    .await
    .unwrap();
    assert_eq!(result.len(), usize::from(!fail));
}

#[rstest]
#[case::generic(None, vec!["unknown", "secret"], "The key is not allowed to access the requested MCP servers: unknown, secret")]
#[case::unknown(Some("agent"), vec!["unknown"], "The key is not allowed to access the requested MCP servers: unknown")]
#[case::group_case(Some("agent"), vec!["GROUP"], "The key is not allowed to access the requested MCP servers: GROUP")]
#[case::server(Some("agent"), vec!["group", "ID"], "MCP server 'ID' is not available to this key: the key is bound to agent 'agent', whose MCP grants do not include this server. Add the server to the agent's object_permission.mcp_servers (edit the agent in the Admin UI or PATCH /v1/agents/agent), or use a key that is not bound to the agent.")]
#[case::group(Some("agent"), vec!["unknown", "group"], "MCP access group 'group' is not available to this key: the key is bound to agent 'agent', whose MCP grants do not include it. Add the group to the agent's object_permission.mcp_access_groups (edit the agent in the Admin UI or PATCH /v1/agents/agent), or use a key that is not bound to the agent.")]
#[tokio::test]
async fn denial_reasons(
    #[case] agent: Option<&str>,
    #[case] requested: Vec<&str>,
    #[case] expected: &str,
) {
    let names: Vec<_> = requested.into_iter().map(str::to_owned).collect();
    let error = denied_access(
        &names,
        agent,
        ready(Ok(vec![server()])),
        &PrefixPolicy::default(),
    )
    .await;
    assert_eq!(error.status(), http::StatusCode::FORBIDDEN);
    let Denial::Forbidden { detail } = error else {
        panic!("expected denial")
    };
    assert_eq!(detail.error, expected);
}

#[tokio::test]
async fn denial_probe_is_lazy_and_fails() {
    let names = ["id".to_owned()];
    let policy = PrefixPolicy::default();
    let generic = denied_access(
        &names,
        None,
        async { panic!("unbound caller needs no probe") },
        &policy,
    )
    .await;
    assert_eq!(generic.status(), http::StatusCode::FORBIDDEN);
    let failure = ScopeError::Permissions(UnionError::Failed("read failed".to_owned()));
    let failed = denied_access(&names, Some("agent"), ready(Err(failure)), &policy).await;
    assert_eq!(failed.status(), http::StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        matches!(failed, Denial::Probe(ScopeError::Permissions(UnionError::Failed(message))) if message == "read failed")
    );
    let no_access = denied_access(&names, Some("agent"), ready(Ok(Vec::new())), &policy).await;
    let Denial::Forbidden { detail } = no_access else {
        panic!("expected denial")
    };
    assert_eq!(
        detail.error,
        "The key is not allowed to access the requested MCP servers: id"
    );
}

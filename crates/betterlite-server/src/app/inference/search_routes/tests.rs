#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::{Extension, Router};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_ops::search_call_routes::ports::{
    SearchTeamLookup as _, SearchToolChecks as _, SearchToolSource as _,
};
use betterlite_websearch::search_tool_access::authorization::SearchToolGrants as _;
use betterlite_websearch::search_tool_access::hook_kwargs::{ParentOtelSpan, SearchCaller};
use betterlite_websearch::search_tool_access::search_metadata::{
    SearchMetadataSource as _, SearchMetadataValue, SearchRequestMetadata,
};
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::access::{
    CachedTeamLookup, KeySearchGrants, KeySearchMetadata, SearchGrantChecks, SearchGrantError,
};
use super::tools::RouterSearchTools;
use crate::app::inference;
use crate::app::inference::router_calls::router_calls;
use crate::auth_context::testing::master_caller;
use crate::proxy_router::handle::RouterHandle;
use crate::routes::tests::{empty_config, state_for};

const RESTRICTED_KEY: &str = r#"{"api_key":"hashed-key","key_alias":"search-key","team_id":"team-1","spend":4,"object_permission":{"object_permission_id":"perm-key","search_tools":["allowed-tool"]}}"#;

const RESTRICTED_TEAM: &str = r#"{"team_id":"team-1","object_permission":{"object_permission_id":"perm-team","search_tools":["allowed-tool"]}}"#;

const SESSION_KEY: &str =
    r#"{"api_key":"hashed-key","key_alias":"dashboard","is_session_token":true}"#;

fn user_key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap()
}

// the raw JSON B1106 wrote under one metadata name
fn raw_entry<'entries>(
    entries: &'entries SearchRequestMetadata,
    name: &str,
) -> Option<&'entries str> {
    match entries.get(name) {
        Some(SearchMetadataValue::Json(raw)) => Some(raw.get()),
        Some(
            SearchMetadataValue::Text(_)
            | SearchMetadataValue::Null
            | SearchMetadataValue::Span(_)
            | SearchMetadataValue::Caller(_),
        )
        | None => None,
    }
}

// the shared ports without a database, so get_team_object answers NoDatabase
fn grants() -> KeySearchGrants {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .unwrap();
    KeySearchGrants {
        key: Arc::new(user_key(RESTRICTED_KEY)),
        teams: Arc::clone(&ports.team_lookup),
    }
}

#[rstest::rstest]
#[case::granted("allowed-tool", None)]
#[case::denied(
    "other-tool",
    Some("Key not allowed to access search tool: other-tool. Allowed search tools: allowed-tool")
)]
#[tokio::test]
async fn the_key_check_reads_the_key_permission(#[case] name: &str, #[case] denial: Option<&str>) {
    let answer = grants().check_key(name, &SearchCaller::default()).await;
    assert_eq!(
        answer.err().map(|error| error.to_string()).as_deref(),
        denial
    );
    let route = SearchGrantChecks.can_key_call_search_tool(name, &user_key(RESTRICTED_KEY));
    assert_eq!(
        route.err().map(|error| error.to_string()).as_deref(),
        denial
    );
}

#[rstest::rstest]
#[case::granted("allowed-tool", None)]
#[case::denied(
    "other-tool",
    Some("Team not allowed to access search tool: other-tool. Allowed search tools: allowed-tool")
)]
#[tokio::test]
async fn the_team_check_reads_the_team_permission(
    #[case] name: &str,
    #[case] denial: Option<&str>,
) {
    let team = LiteLLMTeamTableCachedObj {
        team: serde_json::from_str(RESTRICTED_TEAM).unwrap(),
        last_refreshed_at: None,
    };
    let answer = grants().check_team(name, &team).await;
    assert_eq!(
        answer.err().map(|error| error.to_string()).as_deref(),
        denial
    );
    let route = SearchGrantChecks.can_team_call_search_tool(name, Some(&team.team));
    assert_eq!(
        route.err().map(|error| error.to_string()).as_deref(),
        denial
    );
}

#[rstest::rstest]
#[case::no_span(None)]
#[case::span(Some(ParentOtelSpan::from(tracing::Span::none())))]
#[tokio::test]
async fn the_team_read_goes_through_get_team_object(#[case] span: Option<ParentOtelSpan>) {
    let ports = grants();
    let answer = ports.load_team("team-1", span.as_ref()).await;
    assert!(matches!(
        answer,
        Err(SearchGrantError::Team(TeamLookupError::NoDatabase))
    ));
    let route = CachedTeamLookup {
        teams: Arc::clone(&ports.teams),
    };
    assert!(matches!(
        route.team_object("team-1").await,
        Err(TeamLookupError::NoDatabase)
    ));
}

fn search_tool(name: &str) -> SearchToolEntry {
    SearchToolEntry {
        search_tool_id: Some(format!("{name}-id")),
        search_tool_name: Some(name.to_owned()),
        litellm_params: SearchToolParams {
            search_provider: Some("tavily".to_owned()),
            api_key: None,
            api_base: None,
            extra: IndexMap::new(),
        },
        search_tool_info: None,
    }
}

fn listed_names(source: &RouterSearchTools) -> Vec<Option<String>> {
    let entries = source.entries().unwrap();
    entries
        .iter()
        .map(|entry| entry.search_tool_name.clone())
        .collect()
}

#[test]
fn the_tool_source_lists_nothing_without_a_router() {
    let source = RouterSearchTools {
        router: Arc::new(RouterHandle::new(None)),
    };
    assert!(listed_names(&source).is_empty());
}

// the database sync replaces the router's list in place, so the next request must see the new tools
#[test]
fn the_tool_source_reads_the_current_router_list() {
    let mut parts = RouterParts::from_config(&empty_config(), false, RouterConstruction::default());
    parts.search_tools.push(search_tool("web"));
    let router = ProxyRouter::build(parts).unwrap();
    let handle = Arc::new(RouterHandle::new(Some(router)));
    let source = RouterSearchTools {
        router: Arc::clone(&handle),
    };
    assert_eq!(listed_names(&source), vec![Some("web".to_owned())]);
    let installed = handle.get().unwrap();
    installed
        .search_tools
        .replace(vec![search_tool("news"), search_tool("docs")]);
    assert_eq!(
        listed_names(&source),
        vec![Some("news".to_owned()), Some("docs".to_owned())]
    );
}

#[rstest::rstest]
#[case::key(RESTRICTED_KEY, "hashed-key", "search-key")]
#[case::session_token(SESSION_KEY, "dashboard", "dashboard")]
fn the_metadata_carries_the_sanitized_key_facts(
    #[case] fields: &str,
    #[case] logged: &str,
    #[case] alias: &str,
) {
    let metadata = KeySearchMetadata::new(&user_key(fields)).unwrap();
    let caller = SearchCaller::default();
    assert_eq!(metadata.logged_api_key(&caller).as_deref(), Some(logged));
    let entries = metadata.sanitized_key_metadata(&caller);
    let quoted = |text: &str| format!("\"{text}\"");
    assert_eq!(
        raw_entry(&entries, "user_api_key_hash").map(str::to_owned),
        Some(quoted(logged))
    );
    assert_eq!(
        raw_entry(&entries, "user_api_key_alias").map(str::to_owned),
        Some(quoted(alias))
    );
}

#[test]
fn the_metadata_keeps_the_team_and_the_spend() {
    let metadata = KeySearchMetadata::new(&user_key(RESTRICTED_KEY)).unwrap();
    let entries = metadata.sanitized_key_metadata(&SearchCaller::default());
    assert_eq!(
        raw_entry(&entries, "user_api_key_team_id"),
        Some(r#""team-1""#)
    );
    // UserAPIKeyAuth declares spend a float, so a whole amount logs as 4.0
    assert_eq!(raw_entry(&entries, "user_api_key_spend"), Some("4.0"));
    assert_eq!(
        raw_entry(&entries, "user_api_key_auth_metadata"),
        Some("{}")
    );
}

// inference::mount serves B8276's four paths to the caller the key check sets, so a list body gets _invalid_request's 400 on each
#[rstest::rstest]
#[case::systemone("/systemone")]
#[case::v1_systemone("/v1/systemone")]
#[case::decisions("/decisions")]
#[case::v1_decisions("/v1/decisions")]
#[tokio::test]
async fn the_inference_mount_answers_the_decisions_paths(#[case] path: &str) {
    let state = state_for(&empty_config());
    let calls = router_calls(&state).unwrap();
    let application =
        inference::mount(Router::new(), &state, &calls).layer(Extension(master_caller()));
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"[{"model":"decider","input":"hello"}]"#))
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains("Invalid Decisions request"), "{text}");
}

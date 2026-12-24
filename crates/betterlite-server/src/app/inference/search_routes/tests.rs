#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_websearch::search_tool_access::authorization::SearchToolGrants as _;
use betterlite_websearch::search_tool_access::hook_kwargs::{ParentOtelSpan, SearchCaller};
use betterlite_websearch::search_tool_access::search_metadata::{
    SearchMetadataSource as _, SearchMetadataValue, SearchRequestMetadata,
};
use tokio_util::task::TaskTracker;

use super::access::{KeySearchGrants, KeySearchMetadata, SearchGrantError};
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
}

#[rstest::rstest]
#[case::no_span(None)]
#[case::span(Some(ParentOtelSpan::from(tracing::Span::none())))]
#[tokio::test]
async fn the_team_read_goes_through_get_team_object(#[case] span: Option<ParentOtelSpan>) {
    let answer = grants().load_team("team-1", span.as_ref()).await;
    assert!(matches!(
        answer,
        Err(SearchGrantError::Team(TeamLookupError::NoDatabase))
    ));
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

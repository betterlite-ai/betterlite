#![cfg(test)]

use crate::seed::FixtureSeed;
use crate::tests::{configured_fixture, fixture_scalar, postgres_url};

mod search_seed_contract;

// the principals grants.sql links, plus a viewer the extension leaves without a permission row
const PRINCIPALS: &str = r#""users": [{"user_id": "search-internal"}, {"user_id": "search-viewer"}],
    "teams": [{"team_id": "search-team-open"}, {"team_id": "search-team-config-only"},
              {"team_id": "search-team-shared"}],
    "keys": [
        {"token": "sk-search-key-denied", "user_id": "search-internal",
         "team_id": "search-team-open", "role": "internal_user"},
        {"token": "sk-search-team-denied", "user_id": "search-internal",
         "team_id": "search-team-config-only", "role": "internal_user"},
        {"token": "sk-search-allowed", "user_id": "search-internal",
         "team_id": "search-team-shared", "role": "internal_user"},
        {"token": "sk-search-unrestricted", "user_id": "search-internal",
         "team_id": "search-team-open", "role": "internal_user"},
        {"token": "sk-search-viewer", "user_id": "search-viewer", "role": "proxy_admin_viewer"}
    ]"#;

fn search_seed(dataset: Option<&str>) -> FixtureSeed {
    let document = match dataset {
        Some(name) => format!(r#"{{{PRINCIPALS}, "search_tools": "{name}"}}"#),
        None => format!("{{{PRINCIPALS}}}"),
    };
    serde_json::from_str(&document).unwrap()
}

#[tokio::test]
async fn search_seed_isolation() {
    let seed = search_seed(Some("grants"));
    let first = configured_fixture(&postgres_url(), &seed).await;
    let second = configured_fixture(&postgres_url(), &seed).await;
    let deleted: String = fixture_scalar(
        &first,
        r#"DELETE FROM "LiteLLM_SearchToolsTable" WHERE search_tool_name = 'shared' RETURNING search_tool_id"#,
    )
    .await;
    let revoked: i64 = fixture_scalar(
        &first,
        r#"WITH revoked AS (UPDATE "LiteLLM_ObjectPermissionTable" SET search_tools = ARRAY[]::TEXT[] RETURNING 1)
           SELECT count(*) FROM revoked"#,
    )
    .await;
    let remaining: String = fixture_scalar(
        &second,
        r#"SELECT search_tool_id FROM "LiteLLM_SearchToolsTable" WHERE search_tool_name = 'shared'"#,
    )
    .await;
    let granted: i64 = fixture_scalar(
        &second,
        r#"SELECT count(*) FROM "LiteLLM_ObjectPermissionTable" WHERE search_tools <> ARRAY[]::TEXT[]"#,
    )
    .await;
    first.close_async().await.unwrap();
    second.close_async().await.unwrap();
    assert_eq!(deleted, "search-tool-shared");
    assert_eq!(revoked, 7);
    assert_eq!(remaining, "search-tool-shared");
    assert_eq!(granted, 4);
}

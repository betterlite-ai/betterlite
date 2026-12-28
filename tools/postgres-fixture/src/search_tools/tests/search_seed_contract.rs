#![cfg(test)]

use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::runtime::Builder;

use super::search_seed;
use crate::connection::{PostgresFixture, RandomDatabaseName};
use crate::error::FixtureError;
use crate::search_tools::SearchSeedError;
use crate::seed::{DatabaseFixture, FixtureSeed};
use crate::tests::{configured_fixture, fixture_scalar, postgres_url};

const NO_SEARCH_SCHEMA: &str = r#"SELECT to_regclass('"LiteLLM_SearchToolsTable"') IS NULL
    AND to_regclass('"LiteLLM_ObjectPermissionTable"') IS NULL
    AND NOT EXISTS (SELECT 1 FROM information_schema.columns WHERE column_name = 'object_permission_id')"#;

const CATALOG_ORDER: &str = r#"SELECT string_agg(concat_ws(' ', search_tool_id, search_tool_name,
    to_char(created_at, 'YYYY-MM-DD"T"HH24:MI:SS'), to_char(updated_at, 'YYYY-MM-DD"T"HH24:MI:SS')),
    ',' ORDER BY created_at DESC) FROM "LiteLLM_SearchToolsTable""#;

const CATALOG_JSON: &str = r#"SELECT count(*) FROM "LiteLLM_SearchToolsTable" WHERE
    (search_tool_name = 'shared'
     AND litellm_params = '{"search_provider": "tinyfish", "api_key": "sk-tinyfish-database-shared"}'::jsonb
     AND search_tool_info = '{"description": "Shared tool stored in the database"}'::jsonb)
    OR (search_tool_name = 'db-only'
     AND litellm_params = '{"search_provider": "tinyfish", "api_key": "sk-tinyfish-database-only"}'::jsonb
     AND search_tool_info = '{"description": "Tool only the database holds"}'::jsonb)"#;

const UNIQUE_NAME: &str = r#"SELECT indisunique FROM pg_index
    WHERE indexrelid = '"LiteLLM_SearchToolsTable_search_tool_name_key"'::regclass"#;

// the token column holds LiteLLM's sha256 hex of each key, computed here by Postgres
const KEY_PERMISSIONS: &str = r#"SELECT string_agg(format('%s=%s', seeded.token, array_to_string(permission_row.search_tools, '+')),
    ',' ORDER BY seeded.token COLLATE "C")
    FROM (VALUES ('sk-search-allowed'), ('sk-search-key-denied'), ('sk-search-team-denied'),
                 ('sk-search-unrestricted')) AS seeded(token)
    JOIN "LiteLLM_VerificationToken" AS api_key ON api_key.token = encode(sha256(convert_to(seeded.token, 'UTF8')), 'hex')
    JOIN "LiteLLM_ObjectPermissionTable" AS permission_row USING (object_permission_id)"#;

const TEAM_PERMISSIONS: &str = r#"SELECT string_agg(format('%s=%s', team.team_id, array_to_string(permission_row.search_tools, '+')),
    ',' ORDER BY team.team_id COLLATE "C")
    FROM "LiteLLM_TeamTable" AS team
    JOIN "LiteLLM_ObjectPermissionTable" AS permission_row USING (object_permission_id)"#;

const NEWEST_FIRST: &str = "search-tool-db-only db-only 2025-01-02T00:00:00 2025-01-02T00:00:00,\
    search-tool-shared shared 2025-01-01T00:00:00 2025-01-01T00:00:00";

const KEY_LINKS: &str = "sk-search-allowed=shared,sk-search-key-denied=config-only,\
    sk-search-team-denied=,sk-search-unrestricted=";

const TEAM_LINKS: &str =
    "search-team-config-only=config-only,search-team-open=,search-team-shared=shared";

#[tokio::test]
async fn absent_seed_adds_no_search_schema() {
    let fixture = configured_fixture(&postgres_url(), &search_seed(None)).await;
    let untouched: bool = fixture_scalar(&fixture, NO_SEARCH_SCHEMA).await;
    let keys: i64 = fixture_scalar(
        &fixture,
        r#"SELECT count(*) FROM "LiteLLM_VerificationToken""#,
    )
    .await;
    fixture.close_async().await.unwrap();
    assert!(untouched);
    assert_eq!(keys, 5);
}

#[tokio::test]
async fn empty_installs_only_the_search_table() {
    let fixture = configured_fixture(&postgres_url(), &search_seed(Some("empty"))).await;
    let rows: i64 = fixture_scalar(
        &fixture,
        r#"SELECT count(*) FROM "LiteLLM_SearchToolsTable""#,
    )
    .await;
    let unique: bool = fixture_scalar(&fixture, UNIQUE_NAME).await;
    let no_grants: bool = fixture_scalar(
        &fixture,
        r#"SELECT to_regclass('"LiteLLM_ObjectPermissionTable"') IS NULL"#,
    )
    .await;
    fixture.close_async().await.unwrap();
    assert_eq!(rows, 0);
    assert!(unique);
    assert!(no_grants);
}

#[rstest]
#[case::catalog("catalog")]
#[case::grants("grants")]
#[tokio::test]
async fn catalog_reads_back_newest_first(#[case] dataset: &str) {
    let fixture = configured_fixture(&postgres_url(), &search_seed(Some(dataset))).await;
    let order: String = fixture_scalar(&fixture, CATALOG_ORDER).await;
    let objects: i64 = fixture_scalar(&fixture, CATALOG_JSON).await;
    let unique: bool = fixture_scalar(&fixture, UNIQUE_NAME).await;
    fixture.close_async().await.unwrap();
    assert_eq!(order, NEWEST_FIRST);
    assert_eq!(objects, 2);
    assert!(unique);
}

#[tokio::test]
async fn grants_link_hashed_keys_and_teams() {
    let fixture = configured_fixture(&postgres_url(), &search_seed(Some("grants"))).await;
    let keys: String = fixture_scalar(&fixture, KEY_PERMISSIONS).await;
    let teams: String = fixture_scalar(&fixture, TEAM_PERMISSIONS).await;
    let ungranted: i64 = fixture_scalar(
        &fixture,
        r#"SELECT count(*) FROM "LiteLLM_VerificationToken" WHERE object_permission_id IS NULL"#,
    )
    .await;
    fixture.close_async().await.unwrap();
    assert_eq!(keys, KEY_LINKS);
    assert_eq!(teams, TEAM_LINKS);
    assert_eq!(ungranted, 1);
}

#[test]
fn grants_ride_the_pinned_schema() {
    let database = DatabaseFixture {
        seed: search_seed(Some("grants")),
    };
    let fixture = PostgresFixture::provision_pinned_sync(
        Some(&postgres_url()),
        &database,
        &mut RandomDatabaseName,
    )
    .unwrap();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let order: String = runtime.block_on(fixture_scalar(&fixture, CATALOG_ORDER));
    let keys: String = runtime.block_on(fixture_scalar(&fixture, KEY_PERMISSIONS));
    let teams: String = runtime.block_on(fixture_scalar(&fixture, TEAM_PERMISSIONS));
    drop(runtime);
    fixture.close().unwrap();
    assert_eq!(order, NEWEST_FIRST);
    assert_eq!(keys, KEY_LINKS);
    assert_eq!(teams, TEAM_LINKS);
}

fn without_allowed_key(seed: &mut FixtureSeed) {
    seed.keys
        .retain(|key| key.token.expose_secret() != "sk-search-allowed");
}

fn without_shared_team(seed: &mut FixtureSeed) {
    seed.teams
        .retain(|team| team.team_id != "search-team-shared");
    let allowed = seed
        .keys
        .iter_mut()
        .find(|key| key.token.expose_secret() == "sk-search-allowed")
        .unwrap();
    allowed.team_id = Some("search-team-open".to_owned());
}

#[rstest]
#[case::key(without_allowed_key, "key", "search-permission-key-allowed")]
#[case::team(without_shared_team, "team", "search-permission-team-shared")]
#[tokio::test]
async fn grants_reject_a_missing_principal(
    #[case] remove: fn(&mut FixtureSeed),
    #[case] expected_kind: &str,
    #[case] expected_permission: &str,
) {
    let mut seed = search_seed(Some("grants"));
    remove(&mut seed);
    let result = PostgresFixture::provision_with_name_generator(
        Some(&postgres_url()),
        &seed,
        &mut RandomDatabaseName,
    )
    .resolve()
    .await;
    match result {
        Err(FixtureError::SearchTools(SearchSeedError::MissingPrincipal { kind, permission })) => {
            assert_eq!(kind, expected_kind);
            assert_eq!(permission, expected_permission);
        }
        other => panic!("a grants seed without its principal must fail: {other:?}"),
    }
}

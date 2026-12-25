#![cfg(test)]

use std::collections::BTreeMap;
use std::path::Path;

use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::fs;
use tokio::runtime::{Builder, Runtime};

use crate::connection::{PostgresFixture, RandomDatabaseName};
use crate::daily_usage::{DailyUsageRow, DailyUsageTable};
use crate::scim::ScimSeed;
use crate::scim::model::{ScimTeamRow, ScimUserRow};
use crate::seed::{
    AccessGroupRow, BudgetRow, CallerRole, DatabaseFixture, FixtureSeed, KeyRow, Membership,
    ProjectRow, TeamRow, UserRow,
};
use crate::sql::BASELINE;
use crate::tests::{fixture_scalar, postgres_url};

use super::PinnedSchemaError;

const SCHEMA_COLUMNS: &str = r#"SELECT coalesce(string_agg("table_name"::text || '.' || "column_name"::text, ',' ORDER BY "table_name", "ordinal_position"), '') FROM information_schema.columns WHERE table_schema = current_schema()"#;

const BUDGET_COLUMNS: &str = r#"SELECT string_agg("column_name"::text, ',' ORDER BY "column_name"::text) FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'LiteLLM_BudgetTable'"#;

const TEAM_COLUMNS: &str = r#"SELECT string_agg("column_name"::text, ',' ORDER BY "column_name"::text) FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'LiteLLM_TeamTable'"#;

const BUDGET_VALUES: &str = r#"SELECT concat_ws('|', "budget_id", "max_budget"::text, "soft_budget"::text) FROM "LiteLLM_BudgetTable""#;

const GRANT_DEFAULTS: &str = r#"SELECT concat_ws('|',
    (SELECT count(*)::text FROM "LiteLLM_ProjectTable"),
    (SELECT count(*)::text FROM "LiteLLM_AccessGroupTable"),
    (SELECT count(*)::text FROM "LiteLLM_VerificationToken" WHERE "allowed_routes" = '{}' AND "access_group_ids" = '{}' AND "project_id" IS NULL),
    (SELECT count(*)::text FROM "LiteLLM_BudgetTable" WHERE "allowed_models" = '{}'))"#;

const EXTENSION_VALUES: &str = r#"SELECT concat_ws('|',
    (SELECT count(*)::text FROM "LiteLLM_DailyUserSpend"),
    (SELECT count(*)::text FROM "LiteLLM_DailyTeamSpend"),
    (SELECT count(*)::text FROM "LiteLLM_DailyTagSpend"),
    (SELECT "user_alias" FROM "LiteLLM_UserTable" WHERE "user_id" = 'fixture-user'),
    (SELECT "members"::text FROM "LiteLLM_TeamTable" WHERE "team_id" = 'fixture-team'))"#;

#[tokio::test]
async fn statements_follow_the_manifest() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(super::FIXTURES);
    let manifest = fs::read_to_string(root.join("sql.sha256")).await.unwrap();
    let statements = super::statements().await.unwrap();
    assert_eq!(statements.len(), manifest.lines().count());
    assert_eq!(statements.first().map(String::as_str), Some(BASELINE));
}

#[test]
fn confined_filenames() {
    let sql_root = Path::new("/pinned/sql");
    assert_eq!(
        super::confined_path(sql_root, "20250326162113_baseline.sql").unwrap(),
        sql_root.join("20250326162113_baseline.sql")
    );
    assert!(matches!(
        super::confined_path(sql_root, "../escape.sql"),
        Err(PinnedSchemaError::UnsafeFilename { name }) if name == "../escape.sql"
    ));
    assert!(matches!(
        super::confined_path(sql_root, "nested/file.sql"),
        Err(PinnedSchemaError::UnsafeFilename { name }) if name == "nested/file.sql"
    ));
    assert!(matches!(
        super::confined_path(sql_root, "/absolute.sql"),
        Err(PinnedSchemaError::UnsafeFilename { name }) if name == "/absolute.sql"
    ));
    assert!(matches!(
        super::confined_path(sql_root, ".."),
        Err(PinnedSchemaError::UnsafeFilename { name }) if name == ".."
    ));
}

fn columns_of(runtime: &Runtime, fixture: &PostgresFixture, statement: &str) -> String {
    runtime.block_on(fixture_scalar::<String>(fixture, statement))
}

fn assert_columns(columns: &str, wanted: &[&str]) {
    for name in wanted {
        assert!(
            columns.split(',').any(|column| column == *name),
            "{name} is missing from {columns}"
        );
    }
}

fn seeded_member(user_id: &str, token: &str, role: Option<CallerRole>) -> FixtureSeed {
    let mut seed = FixtureSeed::default();
    seed.users.push(UserRow {
        user_id: user_id.to_owned(),
        user_email: None,
        models: Vec::new(),
    });
    seed.teams.push(TeamRow {
        team_id: "fixture-team".to_owned(),
        team_alias: Some("Fixture Team".to_owned()),
        models: Vec::new(),
        access_group_ids: Vec::new(),
        metadata: BTreeMap::new(),
    });
    seed.memberships.push(Membership {
        user_id: user_id.to_owned(),
        team_id: "fixture-team".to_owned(),
        budget_id: None,
    });
    seed.keys.push(KeyRow {
        token: SecretString::from(token.to_owned()),
        user_id: user_id.to_owned(),
        team_id: Some("fixture-team".to_owned()),
        role,
        blocked: None,
        expires: None,
        models: Vec::new(),
        allowed_routes: Vec::new(),
        access_group_ids: Vec::new(),
        project_id: None,
        metadata: BTreeMap::new(),
    });
    seed
}

fn case_seed() -> DatabaseFixture {
    let mut seed = seeded_member("fixture-admin", "sk-pinned", Some(CallerRole::ProxyAdmin));
    seed.budgets.push(BudgetRow {
        budget_id: "budget-case".to_owned(),
        user_id: "fixture-admin".to_owned(),
        max_budget: Some(Decimal::new(6, 0)),
        soft_budget: Some(Decimal::new(3, 0)),
        allowed_models: Vec::new(),
    });
    DatabaseFixture { seed }
}

fn case_rows(runtime: &Runtime, fixture: &PostgresFixture) -> String {
    let hash = FixtureSeed::key_hash("sk-pinned");
    let statement = format!(
        r#"SELECT concat_ws('|', (SELECT "user_role" FROM "LiteLLM_UserTable" WHERE "user_id" = 'fixture-admin'), (SELECT count(*)::text FROM "LiteLLM_VerificationToken" WHERE "token" = '{hash}'), (SELECT count(*)::text FROM "LiteLLM_VerificationToken" WHERE "token" = 'sk-pinned'))"#
    );
    runtime.block_on(fixture_scalar::<String>(fixture, &statement))
}

fn assert_case_schema(runtime: &Runtime, reference: &PostgresFixture, fixture: &PostgresFixture) {
    assert_eq!(
        columns_of(runtime, reference, SCHEMA_COLUMNS),
        columns_of(runtime, fixture, SCHEMA_COLUMNS),
    );
    assert_columns(
        &columns_of(runtime, fixture, BUDGET_COLUMNS),
        &[
            "soft_budget",
            "allowed_models",
            "tpd_limit",
            "temp_budget_increase",
            "temp_budget_expiry",
        ],
    );
    assert_columns(
        &columns_of(runtime, fixture, TEAM_COLUMNS),
        &["tpd_limit", "default_team_member_models"],
    );
    assert_eq!(
        columns_of(runtime, fixture, BUDGET_VALUES),
        "budget-case|6|3"
    );
    assert_eq!(case_rows(runtime, fixture), "proxy_admin|1|0");
}

#[test]
fn case_seed_gets_the_pinned_schema() {
    let admin_url = postgres_url();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let reference = runtime.block_on(async {
        let statements = super::statements().await.unwrap();
        PostgresFixture::provision_with_statements(Some(&admin_url), statements)
            .resolve()
            .await
            .unwrap()
    });
    let fixture = PostgresFixture::provision_pinned_sync(
        Some(&admin_url),
        &case_seed(),
        &mut RandomDatabaseName,
    )
    .unwrap();
    assert_case_schema(&runtime, &reference, &fixture);
    reference.close().unwrap();
    fixture.close().unwrap();
}

#[test]
fn bare_seed_keeps_the_baseline() {
    let admin_url = postgres_url();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let reference = runtime.block_on(async {
        PostgresFixture::provision_with_statements(Some(&admin_url), vec![BASELINE.to_owned()])
            .resolve()
            .await
            .unwrap()
    });
    let fixture = runtime.block_on(async {
        let case = case_seed();
        PostgresFixture::provision_with_name_generator(
            Some(&admin_url),
            &case.seed,
            &mut RandomDatabaseName,
        )
        .resolve()
        .await
        .unwrap()
    });
    assert_eq!(
        columns_of(&runtime, &reference, SCHEMA_COLUMNS),
        columns_of(&runtime, &fixture, SCHEMA_COLUMNS),
    );
    let budget_columns = columns_of(&runtime, &fixture, BUDGET_COLUMNS);
    assert!(
        !budget_columns
            .split(',')
            .any(|column| column == "allowed_models"),
        "{budget_columns}"
    );
    reference.close().unwrap();
    fixture.close().unwrap();
}

fn daily_row(table: DailyUsageTable, id: &str, entity_id: &str) -> DailyUsageRow {
    DailyUsageRow {
        table,
        id: id.to_owned(),
        entity_id: Some(entity_id.to_owned()),
        date: "2026-01-01".to_owned(),
        key_index: 0,
        model: Some("openai/gpt-5".to_owned()),
        custom_llm_provider: Some("openai".to_owned()),
        model_group: Some("default".to_owned()),
        spend: Decimal::new(125, 2),
        prompt_tokens: 10,
        completion_tokens: 5,
        api_requests: 1,
        successful_requests: 1,
        failed_requests: 0,
    }
}

fn extension_daily_usage() -> Vec<DailyUsageRow> {
    vec![
        daily_row(DailyUsageTable::User, "daily-user", "fixture-user"),
        daily_row(DailyUsageTable::Team, "daily-team", "fixture-team"),
        daily_row(DailyUsageTable::Tag, "daily-tag", "fixture-tag"),
    ]
}

fn extension_scim() -> ScimSeed {
    ScimSeed {
        users: vec![ScimUserRow {
            user_id: "fixture-user".to_owned(),
            created_at: None,
            updated_at: None,
            user_alias: Some("Fixture User".to_owned()),
            sso_user_id: None,
            user_role: None,
            teams: Some(vec!["fixture-team".to_owned()]),
            metadata: None,
        }],
        teams: vec![ScimTeamRow {
            team_id: "fixture-team".to_owned(),
            created_at: None,
            updated_at: None,
            members_with_roles: Vec::new(),
            members: Some(vec!["fixture-user".to_owned()]),
            metadata: None,
        }],
        keys: Vec::new(),
    }
}

fn extension_seed() -> DatabaseFixture {
    let mut seed = seeded_member("fixture-user", "sk-extension", None);
    seed.daily_usage = Some(extension_daily_usage());
    seed.scim = Some(extension_scim());
    DatabaseFixture { seed }
}

#[test]
fn case_seed_extensions_fit_the_pinned_schema() {
    let admin_url = postgres_url();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = PostgresFixture::provision_pinned_sync(
        Some(&admin_url),
        &extension_seed(),
        &mut RandomDatabaseName,
    )
    .unwrap();
    assert_eq!(
        columns_of(&runtime, &fixture, EXTENSION_VALUES),
        "1|1|1|Fixture User|{fixture-user}"
    );
    fixture.close().unwrap();
}

fn granted_seed() -> DatabaseFixture {
    let mut seed = seeded_member("fixture-granted", "sk-granted", None);
    seed.users[0].models = vec!["user-model".to_owned()];
    seed.teams[0].models = vec!["team-model".to_owned()];
    seed.teams[0].access_group_ids = vec!["team-group".to_owned()];
    seed.projects.push(ProjectRow {
        project_id: "project".to_owned(),
        models: vec!["project-model".to_owned()],
        created_by: "fixture-granted".to_owned(),
        updated_by: "fixture-granted".to_owned(),
    });
    seed.access_groups.push(AccessGroupRow {
        access_group_id: "key-group".to_owned(),
        access_group_name: "Key Group".to_owned(),
        access_model_names: vec!["group-model".to_owned()],
    });
    seed.access_groups.push(AccessGroupRow {
        access_group_id: "team-group".to_owned(),
        access_group_name: "Team Group".to_owned(),
        access_model_names: Vec::new(),
    });
    seed.budgets.push(BudgetRow {
        budget_id: "budget-member".to_owned(),
        user_id: "fixture-granted".to_owned(),
        max_budget: None,
        soft_budget: None,
        allowed_models: vec!["member-model".to_owned()],
    });
    seed.memberships[0].budget_id = Some("budget-member".to_owned());
    seed.keys[0].models = vec!["key-model".to_owned()];
    seed.keys[0].allowed_routes = vec!["/v1/models".to_owned()];
    seed.keys[0].access_group_ids = vec!["key-group".to_owned()];
    seed.keys[0].project_id = Some("project".to_owned());
    DatabaseFixture { seed }
}

fn grant_values(runtime: &Runtime, fixture: &PostgresFixture) -> String {
    let hash = FixtureSeed::key_hash("sk-granted");
    let statement = format!(
        r#"SELECT concat_ws('|',
    (SELECT array_to_string("models", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{hash}'),
    (SELECT array_to_string("allowed_routes", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{hash}'),
    (SELECT array_to_string("access_group_ids", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{hash}'),
    (SELECT "project_id" FROM "LiteLLM_VerificationToken" WHERE "token" = '{hash}'),
    (SELECT array_to_string("models", ',') FROM "LiteLLM_UserTable" WHERE "user_id" = 'fixture-granted'),
    (SELECT array_to_string("models", ',') FROM "LiteLLM_TeamTable" WHERE "team_id" = 'fixture-team'),
    (SELECT array_to_string("access_group_ids", ',') FROM "LiteLLM_TeamTable" WHERE "team_id" = 'fixture-team'),
    (SELECT "budget_id" FROM "LiteLLM_TeamMembership" WHERE "user_id" = 'fixture-granted' AND "team_id" = 'fixture-team'),
    (SELECT array_to_string("allowed_models", ',') FROM "LiteLLM_BudgetTable" WHERE "budget_id" = 'budget-member'),
    (SELECT concat_ws(';', array_to_string("models", ','), "created_by", "updated_by") FROM "LiteLLM_ProjectTable" WHERE "project_id" = 'project'),
    (SELECT string_agg("access_group_id" || ':' || "access_group_name" || ':' || array_to_string("access_model_names", ','), ',' ORDER BY "access_group_id") FROM "LiteLLM_AccessGroupTable"))"#
    );
    runtime.block_on(fixture_scalar::<String>(fixture, &statement))
}

#[test]
fn grant_seed_stores_pinned_columns() {
    let admin_url = postgres_url();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = PostgresFixture::provision_pinned_sync(
        Some(&admin_url),
        &granted_seed(),
        &mut RandomDatabaseName,
    )
    .unwrap();
    assert_eq!(
        grant_values(&runtime, &fixture),
        "key-model|/v1/models|key-group|project|user-model|team-model|team-group|budget-member|member-model|project-model;fixture-granted;fixture-granted|key-group:Key Group:group-model,team-group:Team Group:"
    );
    fixture.close().unwrap();
}

#[test]
fn bare_seed_leaves_grant_columns_empty() {
    let admin_url = postgres_url();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = PostgresFixture::provision_pinned_sync(
        Some(&admin_url),
        &case_seed(),
        &mut RandomDatabaseName,
    )
    .unwrap();
    assert_eq!(columns_of(&runtime, &fixture, GRANT_DEFAULTS), "0|0|1|1");
    fixture.close().unwrap();
}

fn single_column_seed() -> DatabaseFixture {
    let mut seed = seeded_member("fixture-granted", "sk-granted", None);
    let mut routes = KeyRow::new("sk-only-routes", "fixture-granted");
    routes.allowed_routes = vec!["/v1/models".to_owned()];
    let mut groups = KeyRow::new("sk-only-groups", "fixture-granted");
    groups.access_group_ids = vec!["key-group".to_owned()];
    let mut project = KeyRow::new("sk-only-project", "fixture-granted");
    project.project_id = Some("route-project".to_owned());
    seed.keys.extend([routes, groups, project]);
    seed.projects.push(ProjectRow {
        project_id: "route-project".to_owned(),
        models: Vec::new(),
        created_by: "fixture-granted".to_owned(),
        updated_by: "fixture-granted".to_owned(),
    });
    seed.access_groups.push(AccessGroupRow {
        access_group_id: "key-group".to_owned(),
        access_group_name: "Key Group".to_owned(),
        access_model_names: Vec::new(),
    });
    DatabaseFixture { seed }
}

fn single_column_rows(runtime: &Runtime, fixture: &PostgresFixture) -> String {
    let routes = FixtureSeed::key_hash("sk-only-routes");
    let groups = FixtureSeed::key_hash("sk-only-groups");
    let project = FixtureSeed::key_hash("sk-only-project");
    let statement = format!(
        r#"SELECT concat_ws('|',
    (SELECT array_to_string("allowed_routes", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{routes}'),
    (SELECT array_to_string("access_group_ids", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{routes}'),
    (SELECT coalesce("project_id", '<null>') FROM "LiteLLM_VerificationToken" WHERE "token" = '{routes}'),
    (SELECT array_to_string("allowed_routes", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{groups}'),
    (SELECT array_to_string("access_group_ids", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{groups}'),
    (SELECT coalesce("project_id", '<null>') FROM "LiteLLM_VerificationToken" WHERE "token" = '{groups}'),
    (SELECT array_to_string("allowed_routes", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{project}'),
    (SELECT array_to_string("access_group_ids", ',') FROM "LiteLLM_VerificationToken" WHERE "token" = '{project}'),
    (SELECT coalesce("project_id", '<null>') FROM "LiteLLM_VerificationToken" WHERE "token" = '{project}'))"#
    );
    runtime.block_on(fixture_scalar::<String>(fixture, &statement))
}

#[test]
fn each_pinned_key_column_is_written_on_its_own() {
    let admin_url = postgres_url();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = PostgresFixture::provision_pinned_sync(
        Some(&admin_url),
        &single_column_seed(),
        &mut RandomDatabaseName,
    )
    .unwrap();
    assert_eq!(
        single_column_rows(&runtime, &fixture),
        "/v1/models||<null>||key-group|<null>|||route-project",
    );
    fixture.close().unwrap();
}

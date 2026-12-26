use super::request;
use crate::app::spend::cli_writer_store;
use crate::routes::tests::{state_for, state_over};
use crate::state::ServerState;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_management::management_envelopes::ResourceResponse;
use betterlite_server_management::team_request_contracts::bulk_members::{
    TeamMemberBudgetUpdateResult, TeamMemberDeleteResult,
};
use betterlite_server_management::team_request_contracts::values::BudgetSource;
use clap::Parser;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use tokio::fs::read_to_string;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) async fn setup() -> (PostgresFixture, Arc<ServerState>, Arc<PostgresStore>) {
    let url = Environment::parse_from(["member-action-tests"])
        .url
        .map(SecretString::from);
    let mut statements = pinned_schema::statements().await.unwrap();
    let seed = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/management/member_actions/fixtures/seed.sql");
    statements.push(read_to_string(seed).await.unwrap());
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: master\n  database_url: {}\n",
        fixture.options.url.expose_secret()
    ))
    .unwrap();
    let store = cli_writer_store(&state_for(&config)).unwrap();
    let state = state_over(&config, Some(RoutedStores::writer_only(Arc::clone(&store))));
    (fixture, state, store)
}

#[tokio::test]
async fn removal_keeps_input_order() {
    let (fixture, state, store) = setup().await;
    let (status, body) = request(&state, "bulk_delete", r#"{"members":[{"user_email":"second@example.com"},{"user_id":"missing"},{"user_email":"second@example.com"},{"user_id":"first"}]}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result: ResourceResponse<Vec<TeamMemberDeleteResult>> =
        serde_json::from_str(&body).unwrap();
    assert_eq!(
        result
            .data
            .iter()
            .map(|row| row.success)
            .collect::<Vec<_>>(),
        [true, false, false, true]
    );
    assert_eq!(
        result.data[1].error.as_deref(),
        Some("User not found in team")
    );
    assert_eq!(
        result.data[2].error.as_deref(),
        Some("Duplicate member in request")
    );
    assert_removed(&store).await;
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}

async fn assert_removed(store: &PostgresStore) {
    let client = store.session().await.unwrap();
    let count: i64 = client
        .query_one(
            r#"SELECT count(*) FROM "LiteLLM_TeamMembership" WHERE team_id='team'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 0);
    let roster: String = client
        .query_one(
            r#"SELECT members_with_roles::text FROM "LiteLLM_TeamTable" WHERE team_id='team'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(!roster.contains("first"));
    assert!(roster.contains("admin"));
}

#[tokio::test]
async fn budgets_preserve_presence_and_shared_rows() {
    let (fixture, state, store) = setup().await;
    let (status, body) = request(&state, "bulk_update", r#"{"members":[{"user_id":"first","max_budget_in_team":0},{"user_id":"missing"},{"user_email":"first@example.com","rpm_limit":99},{"user_id":"second"}]}"#).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_budget_rows(&body);
    let (clear_status, cleared) = request(&state, "bulk_update", r#"{"members":[{"user_id":"first","max_budget_in_team":null,"rpm_limit":null,"allowed_models":null}]}"#).await;
    assert_eq!(clear_status, StatusCode::OK, "{cleared}");
    let inherited: ResourceResponse<Vec<TeamMemberBudgetUpdateResult>> =
        serde_json::from_str(&cleared).unwrap();
    assert_eq!(inherited.data[0].budget_id, None);
    assert_eq!(
        inherited.data[0].max_budget.unwrap().0,
        Decimal::from(50_u32)
    );
    assert!(cleared.contains("team_default"));
    let client = store.session().await.unwrap();
    let limits: (Decimal, i64) = {
        let row = client.query_one(r#"SELECT max_budget::text,rpm_limit FROM "LiteLLM_BudgetTable" WHERE budget_id='shared'"#, &[]).await.unwrap();
        (row.get::<_, String>(0).parse().unwrap(), row.get(1))
    };
    assert_eq!(limits, (Decimal::from(50_u32), 10));
    drop(client);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}

fn assert_budget_rows(body: &str) {
    let result: ResourceResponse<Vec<TeamMemberBudgetUpdateResult>> =
        serde_json::from_str(body).unwrap();
    assert_eq!(
        result
            .data
            .iter()
            .map(|row| row.success)
            .collect::<Vec<_>>(),
        [true, false, false, true]
    );
    assert_eq!(result.data[0].rpm_limit, Some(10));
    assert_eq!(result.data[0].max_budget_source, Some(BudgetSource::Member));
    assert_eq!(
        result.data[0].allowed_models.as_deref(),
        Some(["model-a".to_owned()].as_slice())
    );
    assert_eq!(result.data[1].user_id.as_deref(), Some("missing"));
    assert_eq!(
        result.data[2].user_email.as_deref(),
        Some("first@example.com")
    );
    assert_eq!(result.data[0].max_budget.unwrap().0, Decimal::ZERO);
    assert_ne!(result.data[0].budget_id.as_deref(), Some("shared"));
    assert_eq!(result.data[3].budget_id.as_deref(), Some("shared"));
}

#[rstest]
#[case::update("bulk_update")]
#[case::delete("bulk_delete")]
#[tokio::test]
async fn problems_and_transaction_rollback(#[case] action: &str) {
    let (fixture, state, store) = setup().await;
    let client = store.session().await.unwrap();
    client
        .batch_execute(r#"DELETE FROM "LiteLLM_TeamTable" WHERE team_id='team'"#)
        .await
        .unwrap();
    let (missing_status, missing_body) =
        request(&state, action, r#"{"members":[{"user_id":"first"}]}"#).await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND, "{missing_body}");
    assert!(missing_body.contains("team-not-found"));
    client.batch_execute(r#"INSERT INTO "LiteLLM_TeamTable" (team_id,members_with_roles) VALUES ('team','[{"user_id":"first","role":"user"},{"user_id":"second","role":"user"}]'); CREATE FUNCTION fail_second() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.user_id='second' THEN RAISE EXCEPTION 'injected'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_member BEFORE INSERT OR UPDATE ON "LiteLLM_TeamMembership" FOR EACH ROW EXECUTE FUNCTION fail_second();"#).await.unwrap();
    let (status, body) = request(&state, "bulk_update", r#"{"members":[{"user_id":"first","max_budget_in_team":7},{"user_id":"second","max_budget_in_team":8}]}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(body.contains("Failed to update team member budgets."));
    let count: i64 = client
        .query_one(
            r#"SELECT count(*) FROM "LiteLLM_BudgetTable" WHERE budget_id<>'shared'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(count, 0);
    drop(client);
    drop(state);
    drop(store);
    fixture.close_async().await.unwrap();
}

#![cfg(test)]

use super::fixtures::memory::Memory;
use super::fixtures::scenario::{Input, Scenario, run};
use super::fixtures::{coverage, patch};
use super::member::Catalog;
use std::error::Error as _;

#[tokio::test]
async fn closed_slot_preserves_cause() {
    let memory = Memory::seeded(Scenario::Success).unwrap();
    memory.semaphore.close();
    let catalog = Catalog {
        models: Vec::new(),
        router_aliases: Vec::new(),
        global_aliases: Vec::new(),
    };
    let member = memory.member(&catalog).unwrap();
    let prepared = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "router".to_owned(),
        litellm_params: "{}".to_owned(),
        model_info: "{}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    let error = memory
        .transact(&member, &Mutation::Create(&prepared))
        .await
        .unwrap_err();
    assert!(matches!(error, SlotError::Acquire(_)));
    assert_eq!(error.status(), 500);
    assert_eq!(error.source().unwrap().to_string(), "semaphore closed");
    assert!(memory.events.lock().unwrap().is_empty());
    assert!(memory.rows.lock().unwrap().is_empty());
}

#[tokio::test]
async fn slot_lock() {
    let report = run(&Input::default()).await.unwrap();
    assert_eq!(
        report.events,
        [
            "begin",
            "advisory",
            "team",
            "authorize",
            "names",
            "dependencies",
            "write",
            "commit",
            "publish"
        ]
    );
    assert_eq!(report.status, None);
    assert_eq!(report.rows, 1);
}

#[tokio::test]
async fn slot_released_on_error() {
    let report = run(&Input {
        scenario: Scenario::WriteFailure,
    })
    .await
    .unwrap();
    assert_eq!(report.status, Some(500));
    assert_eq!(report.rows, 0);
    assert_eq!(report.events.last().map(String::as_str), Some("rollback"));
    assert!(!report.events.iter().any(|event| event == "publish"));
}

#[tokio::test]
async fn no_license_quota() {
    let report = run(&Input {
        scenario: Scenario::Plain,
    })
    .await
    .unwrap();
    assert_eq!(report.events, ["write"]);
    assert_eq!(report.rows, 1);
}

#[tokio::test]
async fn native_license_checks_and_paid_tier_quotas_are_absent_the_mit_behavior_is_ava() {
    coverage::unlicensed().await;
}

use super::fixtures::postgres::Database;
use super::member::MemberWrite;
use super::postgres::{Pinned, PostgresSlot};
use super::{LOCK_KEY, Mutation, SlotBackend as _, SlotError, SlotTransaction as _};
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::resource_rows::model::ProxyModelTable;
use rstest::rstest;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::timeout;

#[rstest]
#[case::advisory(false)]
#[case::row(true)]
#[tokio::test]
async fn lock_errors_are_propagated(#[case] row_lock: bool) {
    let db = Database::new().await;
    let mut session = db.store.session().await.unwrap();
    let transaction = session.transaction().await.unwrap();
    transaction.batch_execute("SELECT 1 / 0").await.unwrap_err();
    let pinned = Pinned {
        transaction: &transaction,
    };
    let outcome = if row_lock {
        pinned.row_lock("router-1").await
    } else {
        pinned.advisory_lock().await
    };
    assert!(matches!(outcome, Err(SlotError::Database(_))));
    transaction.rollback().await.unwrap();
}

#[rstest]
#[case::missing_team(Scenario::MissingTeam, 403, "team")]
#[case::missing_catalog(Scenario::MissingCatalog, 403, "team")]
#[case::team_denied(Scenario::TeamDenied, 403, "authorize")]
#[case::dependency_denied(Scenario::DependencyDenied, 403, "dependencies")]
#[case::name_collision(Scenario::CreateConflict, 409, "names")]
#[case::stale(Scenario::Stale, 409, "model")]
#[case::foreign_owner(Scenario::ForeignOwner, 403, "model")]
#[case::foreign_team(Scenario::ForeignTeam, 403, "model")]
#[case::missing_row(Scenario::MissingRow, 403, "model")]
#[tokio::test]
async fn ordered_refusals(
    #[case] scenario: Scenario,
    #[case] status: u16,
    #[case] last_read: &str,
) {
    let report = run(&Input { scenario }).await.unwrap();
    assert_eq!(report.status, Some(status));
    assert_eq!(
        report
            .events
            .iter()
            .rev()
            .take(2)
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["rollback", last_read]
    );
    assert!(!report.events.iter().any(|event| event == "write"));
}

#[tokio::test]
async fn contended_slot() {
    let db = Database::new().await;
    let mut session = db.store.session().await.unwrap();
    let held = session.transaction().await.unwrap();
    held.query("SELECT pg_advisory_xact_lock($1)", &[&5_872_301_i64])
        .await
        .unwrap();
    let backend = PostgresSlot {
        store: &db.store,
        publisher: &db,
    };
    let member = MemberWrite {
        backend: &backend,
        policy: &db,
        catalog: Some(&db.catalog),
        team_id: "team",
        actor_id: Some("actor"),
        model_id: None,
        updated_at: None,
        public_name: "router",
    };
    let prepared = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "router".to_owned(),
        litellm_params: "{\"model\":\"auto_router\"}".to_owned(),
        model_info: "{\"id\":\"router-1\",\"team_id\":\"team\"}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    let mutation = Mutation::Create(&prepared);
    let future = backend.transact(&member, &mutation);
    tokio::pin!(future);
    timeout(Duration::from_millis(100), &mut future)
        .await
        .expect_err("the advisory lock keeps the competing write pending");
    assert_eq!(db.count().await, 0);
    held.commit().await.unwrap();
    future.await.unwrap();
    assert_eq!(db.count().await, 1);
}

#[tokio::test]
async fn concurrent_create() {
    let db = Database::new().await;
    let backend = PostgresSlot {
        store: &db.store,
        publisher: &db,
    };
    let member = MemberWrite {
        backend: &backend,
        policy: &db,
        catalog: Some(&db.catalog),
        team_id: "team",
        actor_id: Some("actor"),
        model_id: None,
        updated_at: None,
        public_name: "router",
    };
    let first = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "router".to_owned(),
        litellm_params: "{\"model\":\"auto_router\"}".to_owned(),
        model_info: "{\"id\":\"router-1\",\"team_id\":\"team\"}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    let mut second = first.clone();
    second.model_id = "router-2".to_owned();
    let first_write = Mutation::Create(&first);
    let second_write = Mutation::Create(&second);
    let (left, right) = tokio::join!(
        backend.transact(&member, &first_write),
        backend.transact(&member, &second_write)
    );
    assert!(matches!(
        (&left, &right),
        (Ok(_), Err(SlotError::NameConflict)) | (Err(SlotError::NameConflict), Ok(_))
    ));
    assert_eq!(db.count().await, 1);
    assert_eq!(db.publishes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let db = Database::new().await;
    let backend = PostgresSlot {
        store: &db.store,
        publisher: &db,
    };
    let member = MemberWrite {
        backend: &backend,
        policy: &db,
        catalog: Some(&db.catalog),
        team_id: "team",
        actor_id: Some("actor"),
        model_id: None,
        updated_at: None,
        public_name: "router",
    };
    let prepared = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "router".to_owned(),
        litellm_params: "{\"model\":\"auto_router\"}".to_owned(),
        model_info: "{\"id\":\"router-1\",\"team_id\":\"team\"}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    let row = backend
        .transact(&member, &Mutation::Create(&prepared))
        .await
        .unwrap();
    assert_eq!(row.fields.model_name, "router");
    pinned_facts(&db).await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let db = Database::new().await;
    db.execute("CREATE TABLE write_effects (id text); CREATE FUNCTION fail_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO write_effects VALUES (NEW.model_id); RAISE EXCEPTION 'injected'; END; $$; CREATE TRIGGER injected AFTER INSERT ON \"LiteLLM_ProxyModelTable\" FOR EACH ROW EXECUTE FUNCTION fail_insert()").await;
    let backend = PostgresSlot {
        store: &db.store,
        publisher: &db,
    };
    let member = MemberWrite {
        backend: &backend,
        policy: &db,
        catalog: Some(&db.catalog),
        team_id: "team",
        actor_id: Some("actor"),
        model_id: None,
        updated_at: None,
        public_name: "router",
    };
    let prepared = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "router".to_owned(),
        litellm_params: "{\"model\":\"auto_router\"}".to_owned(),
        model_info: "{\"id\":\"router-1\",\"team_id\":\"team\"}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    assert!(matches!(
        backend
            .transact(&member, &Mutation::Create(&prepared))
            .await,
        Err(SlotError::Database(_))
    ));
    rollback_facts(&db).await;
    db.execute("DROP TRIGGER injected ON \"LiteLLM_ProxyModelTable\"")
        .await;
    backend
        .transact(&member, &Mutation::Create(&prepared))
        .await
        .unwrap();
    assert_eq!(db.count().await, 1);
}

#[tokio::test]
async fn update_slot() {
    let report = run(&Input {
        scenario: Scenario::Update,
    })
    .await
    .unwrap();
    assert_eq!(report.status, None);
    assert_eq!(
        report.events,
        [
            "begin",
            "advisory",
            "row_lock",
            "team",
            "authorize",
            "model",
            "dependencies",
            "write",
            "commit",
            "publish"
        ]
    );
}

#[tokio::test]
async fn row_lock_and_updates() {
    coverage::row_lock_and_updates().await;
}

#[test]
fn scoped_names_and_aliases() {
    coverage::scoped_names_and_aliases();
}

#[tokio::test]
async fn patch_slot_failures() {
    patch::preserves_slot_failures().await;
}

async fn pinned_facts(db: &Database) {
    let session = db.store.session().await.unwrap();
    let facts = session.query_one("SELECT model_id, created_by, litellm_params->>'model', model_info->>'team_id' FROM \"LiteLLM_ProxyModelTable\"", &[]).await.unwrap();
    assert_eq!(facts.get::<_, String>(0), "router-1");
    assert_eq!(facts.get::<_, String>(1), "actor");
    assert_eq!(facts.get::<_, String>(2), "auto_router");
    assert_eq!(facts.get::<_, String>(3), "team");
    assert_eq!(db.publishes.load(Ordering::SeqCst), 1);
    let available: bool = session
        .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&LOCK_KEY])
        .await
        .unwrap()
        .get(0);
    assert!(available);
}

async fn rollback_facts(db: &Database) {
    assert_eq!(db.count().await, 0);
    assert_eq!(db.publishes.load(Ordering::SeqCst), 0);
    let session = db.store.session().await.unwrap();
    let effects: i64 = session
        .query_one("SELECT count(*) FROM write_effects", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(effects, 0);
}

#[test]
fn refusal_messages() {
    assert_eq!(
        SlotError::Unavailable.to_string(),
        "The auto router's team or model catalog is unavailable."
    );
    assert_eq!(
        SlotError::Ownership.to_string(),
        "Team members can update only their own auto routers."
    );
    assert_eq!(
        SlotError::Stale.to_string(),
        "This auto router changed. Reload it before updating."
    );
    assert_eq!(
        SlotError::NameConflict.to_string(),
        "This auto-router name is already used by a model."
    );
    let refused = SlotError::Refused {
        status: 403,
        message: "policy detail".to_owned(),
    };
    assert_eq!(refused.to_string(), "policy detail");
    assert_eq!(refused.status(), 403);
}

#[rstest]
#[case::object(r#"{"router":"target"}"#, true)]
#[case::encoded(r#""{\"router\":\"target\"}""#, true)]
#[case::other(r#"{"different":"target"}"#, false)]
#[case::null("null", false)]
#[tokio::test]
async fn postgres_team_aliases(#[case] aliases: &str, #[case] conflict: bool) {
    let db = Database::new().await;
    db.store.session().await.unwrap().execute(
        "INSERT INTO \"LiteLLM_ModelTable\" (id, aliases, created_by, updated_by) VALUES (1, $1::text::jsonb, 'actor', 'actor')",
        &[&aliases],
    ).await.unwrap();
    db.execute("UPDATE \"LiteLLM_TeamTable\" SET model_id = 1 WHERE team_id = 'team'")
        .await;
    let outcome = alias_write(&db).await;
    if conflict {
        let error = outcome.unwrap_err();
        assert_eq!(error.status(), 409);
        assert!(matches!(error, SlotError::NameConflict));
    } else {
        assert_eq!(outcome.unwrap().fields.model_name, "router");
    }
    assert_eq!(db.count().await, i64::from(!conflict));
    assert_eq!(db.publishes.load(Ordering::SeqCst), usize::from(!conflict));
}

async fn alias_write(db: &Database) -> Result<ProxyModelTable, SlotError> {
    let backend = PostgresSlot {
        store: &db.store,
        publisher: db,
    };
    let member = MemberWrite {
        backend: &backend,
        policy: db,
        catalog: Some(&db.catalog),
        team_id: "team",
        actor_id: Some("actor"),
        model_id: None,
        updated_at: None,
        public_name: "router",
    };
    let prepared = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "router".to_owned(),
        litellm_params: "{\"model\":\"auto_router\"}".to_owned(),
        model_info: "{\"id\":\"router-1\",\"team_id\":\"team\"}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    backend
        .transact(&member, &Mutation::Create(&prepared))
        .await
}

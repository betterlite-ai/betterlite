#![cfg(test)]

use super::super::member::{Catalog, MemberWrite, check_names};
use super::super::postgres::PostgresSlot;
use super::super::{AutoRouterCapabilitySlot, Mutation, SlotBackend as _, SlotError};
use super::memory::{Memory, row_of};
use super::postgres::Database;
use super::scenario::Scenario;
use crate::model_team_assignment::types::{ModelTable as _, PreparedUpdate};
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::timeout;

pub async fn row_lock_and_updates() {
    let db = Database::new().await;
    let backend = PostgresSlot {
        store: &db.store,
        publisher: &db,
    };
    db.execute("INSERT INTO \"LiteLLM_ProxyModelTable\" (model_id, model_name, litellm_params, model_info, created_by, updated_by, updated_at) VALUES ('router-1', 'router', '{}', '{\"team_id\":\"team\"}', 'actor', 'actor', '2026-01-01')").await;
    let stamp: Timestamp = serde_json::from_str("\"2026-01-01T00:00:00\"").unwrap();
    let member = MemberWrite {
        backend: &backend,
        policy: &db,
        catalog: Some(&db.catalog),
        team_id: "team",
        actor_id: Some("actor"),
        model_id: Some("router-1"),
        updated_at: Some(&stamp),
        public_name: "router",
    };
    let update = PreparedUpdate {
        model_name: "changed".to_owned(),
        litellm_params: "{\"model\":\"openai/test\"}".to_owned(),
        model_info: "{\"team_id\":\"team\"}".to_owned(),
        blocked: Some(true),
    };
    let mutation = Mutation::Update {
        model_id: "router-1",
        update: &update,
        updated_by: Some("updater"),
        updated_at: Some("2026-01-02T03:04:05.123"),
    };
    let row = locked_update(&db, &backend, &member, &mutation).await;
    updated_fields(&row);
    table_updates(&db, &backend, &row).await;
}

async fn table_updates(db: &Database, backend: &PostgresSlot<'_>, row: &ProxyModelTable) {
    let memory = Memory::seeded(Scenario::Plain).unwrap();
    let params = JsonObject::new();
    let member = MemberWrite {
        backend,
        policy: db,
        catalog: Some(&db.catalog),
        team_id: "team",
        actor_id: Some("actor"),
        model_id: Some("router-1"),
        updated_at: row.fields.updated_at.as_ref(),
        public_name: "router",
    };
    let mut slot = AutoRouterCapabilitySlot {
        plain: &memory,
        member: Some(member),
        failure: Mutex::new(None),
        effective_params: &params,
        model_id: Some("router-1"),
    };
    let update = PreparedUpdate {
        model_name: "again".to_owned(),
        litellm_params: "{}".to_owned(),
        model_info: "{\"team_id\":\"team\"}".to_owned(),
        blocked: None,
    };
    let changed = slot.update("router-1", &update).await.unwrap();
    assert_eq!(changed.model_name, "again");
    assert!(changed.blocked);
    slot.update("router-1", &update).await.unwrap_err();
    assert!(matches!(
        slot.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(),
        Some(SlotError::Stale)
    ));
    slot.member = None;
    slot.update("router-1", &update).await.unwrap_err();
}

pub fn scoped_names_and_aliases() {
    let memory = Memory::seeded(Scenario::Success).unwrap();
    let catalog = Catalog {
        models: Vec::new(),
        router_aliases: vec!["router".to_owned()],
        global_aliases: Vec::new(),
    };
    let member = memory.member(&catalog).unwrap();
    let team: LiteLLMTeamTable = serde_json::from_str("{\"team_id\":\"team\"}").unwrap();
    assert!(matches!(
        check_names(&[], &catalog, &team, &member),
        Err(SlotError::NameConflict)
    ));
    let global = Catalog {
        models: Vec::new(),
        router_aliases: Vec::new(),
        global_aliases: vec!["router".to_owned()],
    };
    assert!(matches!(
        check_names(&[], &global, &team, &member),
        Err(SlotError::NameConflict)
    ));
    let empty = Catalog {
        models: Vec::new(),
        router_aliases: Vec::new(),
        global_aliases: Vec::new(),
    };
    team_aliases(&empty, &member);
    name_patterns(&memory, &empty, &team);
}

fn name_patterns(memory: &Memory, catalog: &Catalog, team: &LiteLLMTeamTable) {
    let member = memory.member(catalog).unwrap();
    let mut record = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "internal".to_owned(),
        litellm_params: "{}".to_owned(),
        model_info: "{\"team_id\":\"team\",\"team_public_model_name\":\"rout*\"}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    assert!(matches!(
        check_names(&[row_of(&record).unwrap()], catalog, team, &member),
        Err(SlotError::NameConflict)
    ));
    record.model_info = "{\"team_id\":\"other\",\"team_public_model_name\":\"router\"}".to_owned();
    check_names(&[row_of(&record).unwrap()], catalog, team, &member).unwrap();
    record.model_name = "rout*".to_owned();
    record.model_info = "{\"team_id\":null}".to_owned();
    assert!(matches!(
        check_names(&[row_of(&record).unwrap()], catalog, team, &member),
        Err(SlotError::NameConflict)
    ));
    let configured = Catalog {
        models: vec![("rout?r".to_owned(), JsonObject::new())],
        router_aliases: Vec::new(),
        global_aliases: Vec::new(),
    };
    assert!(matches!(
        check_names(&[], &configured, team, &member),
        Err(SlotError::NameConflict)
    ));
    record.model_name = "ROUTER".to_owned();
    record.model_info = "{}".to_owned();
    check_names(&[row_of(&record).unwrap()], catalog, team, &member).unwrap();
}

async fn locked_update(
    db: &Database,
    backend: &PostgresSlot<'_>,
    member: &MemberWrite<'_>,
    mutation: &Mutation<'_>,
) -> ProxyModelTable {
    let mut session = db.store.session().await.unwrap();
    let held = session.transaction().await.unwrap();
    held.query(
        "SELECT model_id FROM \"LiteLLM_ProxyModelTable\" WHERE model_id = 'router-1' FOR UPDATE",
        &[],
    )
    .await
    .unwrap();
    let future = backend.transact(member, mutation);
    tokio::pin!(future);
    timeout(Duration::from_millis(100), &mut future)
        .await
        .expect_err("the row lock keeps the competing update pending");
    assert_eq!(db.team_checks.load(Ordering::SeqCst), 0);
    held.rollback().await.unwrap();
    let row = future.await.unwrap();
    assert!(matches!(
        backend.transact(member, mutation).await,
        Err(SlotError::Stale)
    ));
    row
}

pub async fn unlicensed() {
    let memory = Memory::seeded(Scenario::Plain).unwrap();
    let params: JsonObject = serde_json::from_str(r#"{"model":"auto_router/complexity_router","complexity_router_config":{"classifier_type":"heuristic_v2"}}"#).unwrap();
    let prepared = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "router".to_owned(),
        litellm_params: serde_json::to_string(&params).unwrap(),
        model_info: "{\"team_id\":\"team\"}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    let first = row_of(&prepared).unwrap();
    let mut second = first.clone();
    second.fields.model_id = "router-2".to_owned();
    let mut third = first.clone();
    third.fields.model_id = "router-3".to_owned();
    *memory.rows.lock().unwrap() = vec![first, second, third];
    let slot = AutoRouterCapabilitySlot {
        plain: &memory,
        member: None,
        failure: Mutex::new(None),
        effective_params: &params,
        model_id: None,
    };
    let new = PreparedModel {
        model_id: "router-4".to_owned(),
        ..prepared
    };
    assert_eq!(slot.create(&new).await.unwrap().model_id, "router-4");
    assert_eq!(memory.rows.lock().unwrap().len(), 4);
    assert_eq!(*memory.events.lock().unwrap(), ["write"]);
}

fn updated_fields(row: &ProxyModelTable) {
    assert_eq!(row.fields.model_name, "changed");
    assert_eq!(row.fields.updated_by.as_deref(), Some("updater"));
    assert_eq!(
        row.fields.updated_at,
        serde_json::from_str::<Option<Timestamp>>("\"2026-01-02T03:04:05.123\"").unwrap()
    );
    assert!(row.fields.blocked);
}

fn team_aliases(catalog: &Catalog, member: &MemberWrite<'_>) {
    let aliases: LiteLLMTeamTable = serde_json::from_str(r#"{"team_id":"team","litellm_model_table":{"created_by":"actor","updated_by":"actor","model_aliases":{"router":"model"}}}"#).unwrap();
    assert!(matches!(
        check_names(&[], catalog, &aliases, member),
        Err(SlotError::NameConflict)
    ));
    let encoded: LiteLLMTeamTable = serde_json::from_str(r#"{"team_id":"team","litellm_model_table":{"created_by":"actor","updated_by":"actor","model_aliases":"{\"router\":\"model\"}"}}"#).unwrap();
    assert!(matches!(
        check_names(&[], catalog, &encoded, member),
        Err(SlotError::NameConflict)
    ));
}

#![cfg(test)]

use std::collections::BTreeSet;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

use betterlite_db::postgres_store::session::PostgresStore;
use chrono::NaiveDateTime;
use deadpool_postgres::GenericClient;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::postgres_support::TestDatabase;
use crate::access_group_read::database::AccessGroupReadDatabase as _;
use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_read::protocols::postgres::PgAccessGroupTables;
use crate::access_group_read::protocols::records::{AccessGroupRecord, AgentRecord};
use crate::access_group_read::protocols::tables::{
    AccessGroupTable as _, AccessGroupTx as _, AgentTable as _, KeyTable, TeamTable, TeamWhere,
};
use crate::access_group_read::types::{AccessGroupCreateRequest, AccessGroupUpdateRequest};
use crate::access_group_write::database::{
    AccessGroupWriteDatabase as _, PostgresAccessGroupWrite,
};
use crate::access_group_write::effects::{
    MemberTarget, MembershipDirection, MembershipEdit, PostCommitEffects, TransactionEffects,
};
use crate::access_group_write::error::AccessGroupWriteError;

const SEEDED_AT: &str = "2000-01-01 00:00:00";

fn seeded_at() -> NaiveDateTime {
    NaiveDateTime::parse_from_str(SEEDED_AT, "%Y-%m-%d %H:%M:%S")
        .expect("the seed timestamp parses")
}

// The one effect a test makes fail; a single field keeps clippy's bool limit off the effects
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Failure {
    #[default]
    None,
    AddKeys,
    DetachAgents,
    CacheGroup,
    Invalidate,
}

// The real membership loops B2340 owns, written here so the pinned rows and rollbacks run independently
#[derive(Clone, Default)]
struct TestEffects {
    failure: Failure,
    calls: Arc<Mutex<Vec<String>>>,
}

impl TestEffects {
    fn with(failure: Failure) -> Self {
        Self {
            failure,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn record(&self, label: &str) {
        self.calls
            .lock()
            .expect("the effect calls")
            .push(label.to_owned());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("the effect calls").clone()
    }

    fn recorded(&self, label: &str, failure: Failure) -> Result<(), AccessGroupWriteError> {
        self.record(label);
        // Failure::None marks an effect no test can make fail, not a script that matches it
        if failure == Failure::None || self.failure != failure {
            return Ok(());
        }
        let message = match failure {
            Failure::None => "no failure",
            Failure::AddKeys => "key membership failed",
            Failure::DetachAgents => "agent detach failed",
            Failure::CacheGroup => "cache failed",
            Failure::Invalidate => "invalidate failed",
        };
        Err(AccessGroupWriteError::internal(message))
    }
}

fn updated_membership(
    existing: Option<Vec<String>>,
    access_group_id: &str,
    direction: MembershipDirection,
) -> Vec<String> {
    let mut groups = existing.unwrap_or_default();
    match direction {
        MembershipDirection::Add => {
            if !groups.iter().any(|id| id.as_str() == access_group_id) {
                groups.push(access_group_id.to_owned());
            }
        }
        MembershipDirection::Remove => groups.retain(|id| id.as_str() != access_group_id),
    }
    groups
}

async fn change_team_membership<Table>(
    table: &Table,
    ids: &[String],
    access_group_id: &str,
    direction: MembershipDirection,
) -> Result<(), AccessGroupWriteError>
where
    Table: TeamTable,
{
    for team_id in ids {
        let Some(team) = table.find(team_id).await? else {
            continue;
        };
        let groups = updated_membership(team.access_group_ids, access_group_id, direction);
        table.set_access_group_ids(team_id, &groups).await?;
    }
    Ok(())
}

async fn change_key_membership<Table>(
    table: &Table,
    access_group_id: &str,
    direction: MembershipDirection,
    ids: &[String],
) -> Result<(), AccessGroupWriteError>
where
    Table: KeyTable,
{
    let mut rows: Vec<(String, Vec<String>)> = Vec::with_capacity(ids.len());
    for token in ids {
        if let Some(key) = table.find(token).await? {
            rows.push((
                token.clone(),
                updated_membership(key.access_group_ids, access_group_id, direction),
            ));
        }
    }
    for (token, groups) in rows {
        table.set_access_group_ids(&token, &groups).await?;
    }
    Ok(())
}

impl TransactionEffects for TestEffects {
    async fn change_membership<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        edit: MembershipEdit<'_>,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        if self.failure == Failure::AddKeys
            && edit.target == MemberTarget::Key
            && edit.direction == MembershipDirection::Add
        {
            return Err(AccessGroupWriteError::internal("key membership failed"));
        }
        match edit.target {
            MemberTarget::Team => {
                let table = tx.litellm_teamtable();
                change_team_membership(&table, edit.ids, edit.access_group_id, edit.direction).await
            }
            MemberTarget::Key => {
                let table = tx.litellm_verificationtoken();
                change_key_membership(&table, edit.access_group_id, edit.direction, edit.ids).await
            }
        }
    }

    async fn detach_agents<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        access_group_id: &str,
    ) -> Result<Vec<String>, AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        self.record("detach_agents");
        if self.failure == Failure::DetachAgents {
            return Err(AccessGroupWriteError::internal("agent detach failed"));
        }
        let table = tx.litellm_agentstable();
        let carrying: Vec<AgentRecord> = table.find_carrying(access_group_id).await?;
        let mut detached = Vec::with_capacity(carrying.len());
        for agent in carrying {
            let groups = updated_membership(
                agent.access_group_ids,
                access_group_id,
                MembershipDirection::Remove,
            );
            table.set_access_group_ids(&agent.agent_id, &groups).await?;
            detached.push(agent.agent_id);
        }
        Ok(detached)
    }
}

impl PostCommitEffects for TestEffects {
    fn cache_group(
        &self,
        _record: &AccessGroupRecord,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        ready(self.recorded("cache_group", Failure::CacheGroup))
    }

    fn invalidate_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        ready(self.recorded("invalidate_group", Failure::Invalidate))
    }

    fn detach_registry(
        &self,
        _agent_ids: &[String],
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        ready(self.recorded("registry_detach", Failure::None))
    }

    fn patch_caches(
        &self,
        target: MemberTarget,
        _ids: &[String],
        _access_group_id: &str,
        direction: MembershipDirection,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        ready(self.recorded(cache_label(target, direction), Failure::None))
    }
}

const fn cache_label(target: MemberTarget, direction: MembershipDirection) -> &'static str {
    match (target, direction) {
        (MemberTarget::Team, MembershipDirection::Add) => "team_caches:add",
        (MemberTarget::Team, MembershipDirection::Remove) => "team_caches:remove",
        (MemberTarget::Key, MembershipDirection::Add) => "key_caches:add",
        (MemberTarget::Key, MembershipDirection::Remove) => "key_caches:remove",
    }
}

fn store(database: &TestDatabase) -> Arc<PostgresStore> {
    Arc::new(PostgresStore {
        pool: Some(database.pool.clone()),
    })
}

fn create_request(name: &str, teams: &[&str], keys: &[&str]) -> AccessGroupCreateRequest {
    AccessGroupCreateRequest {
        access_group_name: name.to_owned(),
        description: Some("Math tools".to_owned()),
        access_model_names: Some(vec!["model-a".to_owned()]),
        access_mcp_server_ids: Some(vec!["server-a".to_owned()]),
        access_agent_ids: Some(vec!["agent-a".to_owned()]),
        assigned_team_ids: Some(teams.iter().map(|team| String::from(*team)).collect()),
        assigned_key_ids: Some(keys.iter().map(|key| String::from(*key)).collect()),
    }
}

async fn seed_members(database: &TestDatabase) {
    database
        .execute(
            r#"INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "access_group_ids") VALUES ('t1', 'One', '{}'), ('t2', 'Two', '{}'), ('t3', 'Three', '{}')"#,
            &[],
        )
        .await;
    database
        .execute(
            r#"INSERT INTO "LiteLLM_VerificationToken" ("token", "access_group_ids") VALUES ('k1', '{}'), ('k2', '{}'), ('k3', '{}')"#,
            &[],
        )
        .await;
}

async fn member_groups<Record, Query, Groups>(query: Query, groups: Groups) -> Vec<String>
where
    Query: Future<Output = Result<Option<Record>, AccessGroupStoreError>>,
    Groups: FnOnce(Record) -> Option<Vec<String>>,
{
    let row = query
        .await
        .expect("the member query runs")
        .expect("the member row");
    groups(row).unwrap_or_default()
}

async fn team_groups<C>(tables: &PgAccessGroupTables<'_, C>, team_id: &str) -> Vec<String>
where
    C: GenericClient + Sync,
{
    let table = tables.litellm_teamtable();
    member_groups(table.find(team_id), |team| team.access_group_ids).await
}

async fn key_groups<C>(tables: &PgAccessGroupTables<'_, C>, token: &str) -> Vec<String>
where
    C: GenericClient + Sync,
{
    let table = tables.litellm_verificationtoken();
    member_groups(table.find(token), |key| key.access_group_ids).await
}

async fn stored_group<C>(
    tables: &PgAccessGroupTables<'_, C>,
    access_group_id: &str,
) -> Option<AccessGroupRecord>
where
    C: GenericClient + Sync,
{
    tables
        .litellm_accessgrouptable()
        .find_by_id(access_group_id)
        .await
        .expect("the access group query runs")
}

async fn agent_groups<C>(tables: &PgAccessGroupTables<'_, C>, agent_id: &str) -> Vec<String>
where
    C: GenericClient + Sync,
{
    let statement = r#"SELECT "access_group_ids" FROM "LiteLLM_AgentsTable" WHERE "agent_id" = $1"#;
    let rows = tables
        .client
        .query(statement, &[&agent_id])
        .await
        .expect("the agent row reads");
    let Some(row) = rows.first() else {
        return Vec::new();
    };
    let groups: Option<Vec<String>> = row
        .try_get("access_group_ids")
        .expect("the agent column decodes");
    groups.unwrap_or_default()
}

pub(crate) async fn pinned_rows(database: &TestDatabase) {
    seed_members(database).await;
    let write = PostgresAccessGroupWrite {
        store: store(database),
        effects: TestEffects::default(),
    };
    let request = create_request("math", &["t1", "t2"], &["k1", "k2"]);
    let created = create_and_reads(&write, &request).await;

    let client = database.client().await;
    let tables = PgAccessGroupTables { client: &client };
    assert_created(&tables, &created).await;
    assert_create_rejections(&write, &request).await;

    let update = touching_update();
    reset_timestamp(database, &created.access_group_id).await;
    apply_update(&write, &tables, &created, &update).await;
    delete_and_check(database, &write, &tables, &created).await;
    assert_missing(&write, &update).await;
}

async fn create_and_reads(
    write: &PostgresAccessGroupWrite<TestEffects>,
    request: &AccessGroupCreateRequest,
) -> AccessGroupRecord {
    let created = write
        .create(request, Some("creator".to_owned()))
        .await
        .expect("the group creates");
    assert_created_fields(&created);
    assert_reads(write, &created).await;
    created
}

async fn assert_reads(write: &PostgresAccessGroupWrite<TestEffects>, created: &AccessGroupRecord) {
    let listed = write
        .list_newest_first()
        .await
        .expect("the list query runs");
    assert_eq!(listed, vec![created.clone()]);
    let found = write
        .find_by_id(&created.access_group_id)
        .await
        .expect("the id query runs");
    assert_eq!(found, Some(created.clone()));
    let carrying = TeamWhere::CarryingAny(vec![created.access_group_id.clone()]);
    let teams = write
        .find_teams(&carrying)
        .await
        .expect("the team query runs");
    let mut team_ids: Vec<&str> = teams.iter().map(|team| team.team_id.as_str()).collect();
    team_ids.sort_unstable();
    assert_eq!(team_ids, vec!["t1", "t2"]);
}

fn assert_created_fields(created: &AccessGroupRecord) {
    assert_eq!(created.access_group_name, "math");
    assert_eq!(created.description.as_deref(), Some("Math tools"));
    assert_eq!(created.created_by.as_deref(), Some("creator"));
    assert_eq!(created.updated_by.as_deref(), Some("creator"));
    assert_eq!(created.created_at, created.updated_at);
    assert_eq!(
        Uuid::parse_str(&created.access_group_id)
            .expect("the id is a UUID")
            .get_version_num(),
        4_usize
    );
}

async fn assert_created<C>(tables: &PgAccessGroupTables<'_, C>, created: &AccessGroupRecord)
where
    C: GenericClient + Sync,
{
    assert_eq!(
        stored_group(tables, &created.access_group_id).await,
        Some(created.clone())
    );
    assert_membership(
        tables,
        &created.access_group_id,
        &["t1", "t2"],
        &["k1", "k2"],
        true,
    )
    .await;
    assert_membership(tables, &created.access_group_id, &["t3"], &["k3"], false).await;
}

async fn assert_create_rejections(
    write: &PostgresAccessGroupWrite<TestEffects>,
    request: &AccessGroupCreateRequest,
) {
    let duplicate = write
        .create(request, Some("creator".to_owned()))
        .await
        .expect_err("the name is taken");
    assert!(matches!(
        duplicate,
        AccessGroupWriteError::DuplicateName { .. }
    ));
    let unknown_team = create_request("ghost-teams", &["ghost"], &[]);
    let unknown = write
        .create(&unknown_team, None)
        .await
        .expect_err("the team is unknown");
    assert!(matches!(
        unknown,
        AccessGroupWriteError::UnknownTeams { .. }
    ));
}

async fn assert_membership<C>(
    tables: &PgAccessGroupTables<'_, C>,
    access_group_id: &str,
    teams: &[&str],
    keys: &[&str],
    present: bool,
) where
    C: GenericClient + Sync,
{
    for team_id in teams {
        let groups = team_groups(tables, team_id).await;
        assert_eq!(
            groups.iter().any(|id| id.as_str() == access_group_id),
            present,
            "team {team_id}"
        );
    }
    for token in keys {
        let groups = key_groups(tables, token).await;
        assert_eq!(
            groups.iter().any(|id| id.as_str() == access_group_id),
            present,
            "key {token}"
        );
    }
}

fn touching_update() -> AccessGroupUpdateRequest {
    let fields: BTreeSet<String> = [
        "access_group_name",
        "description",
        "assigned_team_ids",
        "assigned_key_ids",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    AccessGroupUpdateRequest {
        access_group_name: Some("renamed".to_owned()),
        description: None,
        access_model_names: None,
        access_mcp_server_ids: None,
        access_agent_ids: None,
        assigned_team_ids: Some(vec!["t2".to_owned(), "t3".to_owned()]),
        assigned_key_ids: Some(vec!["k3".to_owned()]),
        fields_set: fields,
    }
}

async fn reset_timestamp(database: &TestDatabase, access_group_id: &str) {
    let id = access_group_id.to_owned();
    database
        .execute(
            r#"UPDATE "LiteLLM_AccessGroupTable" SET "updated_at" = TIMESTAMP '2000-01-01 00:00:00' WHERE "access_group_id" = $1"#,
            &[&id],
        )
        .await;
}

async fn apply_update<C>(
    write: &PostgresAccessGroupWrite<TestEffects>,
    tables: &PgAccessGroupTables<'_, C>,
    created: &AccessGroupRecord,
    update: &AccessGroupUpdateRequest,
) where
    C: GenericClient + Sync,
{
    let updated = write
        .update(&created.access_group_id, update, Some("editor".to_owned()))
        .await
        .expect("the group updates");
    assert_eq!(updated.access_group_name, "renamed");
    assert_eq!(updated.description, None);
    assert_eq!(updated.updated_by.as_deref(), Some("editor"));
    assert_eq!(updated.created_at, created.created_at);
    assert!(updated.updated_at > seeded_at());
    assert_update_calls(write);
    assert_eq!(
        stored_group(tables, &created.access_group_id).await,
        Some(updated.clone())
    );
    assert_membership(
        tables,
        &created.access_group_id,
        &["t2", "t3"],
        &["k3"],
        true,
    )
    .await;
    assert_membership(
        tables,
        &created.access_group_id,
        &["t1"],
        &["k1", "k2"],
        false,
    )
    .await;
}

fn assert_update_calls(write: &PostgresAccessGroupWrite<TestEffects>) {
    assert_eq!(
        write.effects.calls(),
        vec![
            "cache_group",
            "team_caches:add",
            "key_caches:add",
            "cache_group",
            "team_caches:add",
            "team_caches:remove",
            "key_caches:add",
            "key_caches:remove",
        ]
    );
}

async fn delete_and_check<C>(
    database: &TestDatabase,
    write: &PostgresAccessGroupWrite<TestEffects>,
    tables: &PgAccessGroupTables<'_, C>,
    created: &AccessGroupRecord,
) where
    C: GenericClient + Sync,
{
    let agent_access = vec![created.access_group_id.clone()];
    let parameters: [&(dyn ToSql + Sync); 1] = [&agent_access];
    database
        .execute(
            r#"INSERT INTO "LiteLLM_AgentsTable" ("agent_id", "agent_name", "agent_card_params", "created_by", "updated_by", "access_group_ids") VALUES ('agent-a', 'agent-a', '{}', 'seed', 'seed', $1)"#,
            &parameters,
        )
        .await;
    // Rows that carry the group while missing from the stored arrays: the delete must strip these too
    database
        .execute(
            r#"UPDATE "LiteLLM_TeamTable" SET "access_group_ids" = $1 WHERE "team_id" = 't1'"#,
            &parameters,
        )
        .await;
    database
        .execute(
            r#"UPDATE "LiteLLM_VerificationToken" SET "access_group_ids" = $1 WHERE "token" = 'k2'"#,
            &parameters,
        )
        .await;
    write
        .delete(&created.access_group_id)
        .await
        .expect("the group deletes");
    assert_eq!(stored_group(tables, &created.access_group_id).await, None);
    assert_membership(
        tables,
        &created.access_group_id,
        &["t2", "t3"],
        &["k3"],
        false,
    )
    .await;
    assert!(team_groups(tables, "t1").await.is_empty());
    assert!(key_groups(tables, "k2").await.is_empty());
    assert!(agent_groups(tables, "agent-a").await.is_empty());
}

async fn assert_missing(
    write: &PostgresAccessGroupWrite<TestEffects>,
    update: &AccessGroupUpdateRequest,
) {
    let missing_update = write
        .update("absent", update, None)
        .await
        .expect_err("no row matches the id");
    assert!(matches!(
        missing_update,
        AccessGroupWriteError::NotFound { .. }
    ));
    let missing_delete = write
        .delete("absent")
        .await
        .expect_err("no row matches the id");
    assert!(matches!(
        missing_delete,
        AccessGroupWriteError::NotFound { .. }
    ));
}

pub(crate) async fn failure_effects(database: &TestDatabase) {
    seed_members(database).await;
    let client = database.client().await;
    let tables = PgAccessGroupTables { client: &client };
    let committed_id = cache_failure_keeps_row(database, &tables).await;
    rollback_leaves_members(database, &tables).await;
    delete_failures_keep_rows(database, &tables, &committed_id).await;
}

async fn cache_failure_keeps_row<C>(
    database: &TestDatabase,
    tables: &PgAccessGroupTables<'_, C>,
) -> String
where
    C: GenericClient + Sync,
{
    let write = PostgresAccessGroupWrite {
        store: store(database),
        effects: TestEffects::with(Failure::CacheGroup),
    };
    let request = create_request("cache-fails", &["t1"], &["k1"]);
    let error = write
        .create(&request, Some("creator".to_owned()))
        .await
        .expect_err("the cache write fails after the commit");
    assert_eq!(error.to_string(), "cache failed");
    assert_eq!(write.effects.calls(), vec!["cache_group"]);
    let committed = tables
        .litellm_accessgrouptable()
        .find_by_name("cache-fails")
        .await
        .expect("the name query runs")
        .expect("the committed row");
    let committed_id = committed.access_group_id.clone();
    assert_membership(tables, &committed_id, &["t1"], &["k1"], true).await;
    committed_id
}

async fn rollback_leaves_members<C>(database: &TestDatabase, tables: &PgAccessGroupTables<'_, C>)
where
    C: GenericClient + Sync,
{
    let before_team = team_groups(tables, "t1").await;
    let before_key = key_groups(tables, "k1").await;
    let write = PostgresAccessGroupWrite {
        store: store(database),
        effects: TestEffects::with(Failure::AddKeys),
    };
    let request = create_request("tx-fails", &["t1"], &["k1"]);
    let error = write
        .create(&request, Some("creator".to_owned()))
        .await
        .expect_err("the key membership write fails");
    assert_eq!(error.to_string(), "key membership failed");
    assert_eq!(
        tables
            .litellm_accessgrouptable()
            .find_by_name("tx-fails")
            .await
            .expect("the name query runs"),
        None
    );
    assert_eq!(team_groups(tables, "t1").await, before_team);
    assert_eq!(key_groups(tables, "k1").await, before_key);
}

async fn delete_failures_keep_rows<C>(
    database: &TestDatabase,
    tables: &PgAccessGroupTables<'_, C>,
    committed_id: &str,
) where
    C: GenericClient + Sync,
{
    let write = PostgresAccessGroupWrite {
        store: store(database),
        effects: TestEffects::with(Failure::DetachAgents),
    };
    let error = write
        .delete(committed_id)
        .await
        .expect_err("the agent detach fails");
    assert_eq!(error.to_string(), "agent detach failed");
    assert!(stored_group(tables, committed_id).await.is_some());
    assert_membership(tables, committed_id, &["t1"], &["k1"], true).await;

    let invalidate_write = PostgresAccessGroupWrite {
        store: store(database),
        effects: TestEffects::with(Failure::Invalidate),
    };
    let invalidate_error = invalidate_write
        .delete(committed_id)
        .await
        .expect_err("the invalidation fails after the commit");
    assert_eq!(invalidate_error.to_string(), "invalidate failed");
    assert_eq!(
        invalidate_write.effects.calls(),
        vec!["detach_agents", "invalidate_group"]
    );
    assert_eq!(stored_group(tables, committed_id).await, None);
    assert_membership(tables, committed_id, &["t1"], &["k1"], false).await;
}

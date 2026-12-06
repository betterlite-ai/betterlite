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
use crate::access_group_read::protocols::postgres::PgAccessGroupTables;
use crate::access_group_read::protocols::records::{AccessGroupRecord, AgentRecord};
use crate::access_group_read::protocols::tables::{
    AccessGroupTable as _, AccessGroupTx as _, AgentTable as _, KeyTable as _, TeamTable as _,
};
use crate::access_group_read::types::{AccessGroupCreateRequest, AccessGroupUpdateRequest};
use crate::access_group_write::database::{
    AccessGroupWriteDatabase as _, PostgresAccessGroupWrite,
};
use crate::access_group_write::effects::{
    MembershipDirection, PostCommitEffects, TransactionEffects,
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
}

fn membership_added(existing: Option<Vec<String>>, access_group_id: &str) -> Vec<String> {
    let mut groups = existing.unwrap_or_default();
    if !groups.iter().any(|id| id.as_str() == access_group_id) {
        groups.push(access_group_id.to_owned());
    }
    groups
}

fn membership_removed(existing: Option<Vec<String>>, access_group_id: &str) -> Vec<String> {
    existing
        .unwrap_or_default()
        .into_iter()
        .filter(|id| id.as_str() != access_group_id)
        .collect()
}

impl TransactionEffects for TestEffects {
    async fn add_teams<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        self.record("add_teams");
        let table = tx.litellm_teamtable();
        for team_id in ids {
            let Some(team) = table.find(team_id).await? else {
                continue;
            };
            let groups = membership_added(team.access_group_ids, access_group_id);
            table.set_access_group_ids(team_id, &groups).await?;
        }
        Ok(())
    }

    async fn remove_teams<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        self.record("remove_teams");
        let table = tx.litellm_teamtable();
        for team_id in ids {
            let Some(team) = table.find(team_id).await? else {
                continue;
            };
            let groups = membership_removed(team.access_group_ids, access_group_id);
            table.set_access_group_ids(team_id, &groups).await?;
        }
        Ok(())
    }

    async fn add_keys<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        self.record("add_keys");
        if self.failure == Failure::AddKeys {
            return Err(AccessGroupWriteError::internal("key membership failed"));
        }
        let table = tx.litellm_verificationtoken();
        for token in ids {
            let Some(key) = table.find(token).await? else {
                continue;
            };
            let groups = membership_added(key.access_group_ids, access_group_id);
            table.set_access_group_ids(token, &groups).await?;
        }
        Ok(())
    }

    async fn remove_keys<C>(
        &self,
        tx: &PgAccessGroupTables<'_, C>,
        ids: &[String],
        access_group_id: &str,
    ) -> Result<(), AccessGroupWriteError>
    where
        C: GenericClient + Sync,
    {
        self.record("remove_keys");
        let table = tx.litellm_verificationtoken();
        for token in ids {
            let Some(key) = table.find(token).await? else {
                continue;
            };
            let groups = membership_removed(key.access_group_ids, access_group_id);
            table.set_access_group_ids(token, &groups).await?;
        }
        Ok(())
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
            let groups = membership_removed(agent.access_group_ids, access_group_id);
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
        self.record("cache_group");
        if self.failure == Failure::CacheGroup {
            return ready(Err(AccessGroupWriteError::internal("cache failed")));
        }
        ready(Ok(()))
    }

    fn invalidate_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        self.record("invalidate_group");
        if self.failure == Failure::Invalidate {
            return ready(Err(AccessGroupWriteError::internal("invalidate failed")));
        }
        ready(Ok(()))
    }

    fn detach_registry(
        &self,
        _agent_ids: &[String],
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        self.record("detach_registry");
        ready(Ok(()))
    }

    fn patch_team_caches(
        &self,
        _ids: &[String],
        _access_group_id: &str,
        direction: MembershipDirection,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let label = match direction {
            MembershipDirection::Add => "team_caches:add",
            MembershipDirection::Remove => "team_caches:remove",
        };
        self.record(label);
        ready(Ok(()))
    }

    fn patch_key_caches(
        &self,
        _ids: &[String],
        _access_group_id: &str,
        direction: MembershipDirection,
    ) -> impl Future<Output = Result<(), AccessGroupWriteError>> + Send {
        let label = match direction {
            MembershipDirection::Add => "key_caches:add",
            MembershipDirection::Remove => "key_caches:remove",
        };
        self.record(label);
        ready(Ok(()))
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

async fn team_groups<C: GenericClient + Sync>(
    tables: &PgAccessGroupTables<'_, C>,
    team_id: &str,
) -> Vec<String> {
    tables
        .litellm_teamtable()
        .find(team_id)
        .await
        .expect("the team query runs")
        .expect("the team row")
        .access_group_ids
        .unwrap_or_default()
}

async fn key_groups<C: GenericClient + Sync>(
    tables: &PgAccessGroupTables<'_, C>,
    token: &str,
) -> Vec<String> {
    tables
        .litellm_verificationtoken()
        .find(token)
        .await
        .expect("the key query runs")
        .expect("the key row")
        .access_group_ids
        .unwrap_or_default()
}

async fn stored_group<C: GenericClient + Sync>(
    tables: &PgAccessGroupTables<'_, C>,
    access_group_id: &str,
) -> Option<AccessGroupRecord> {
    tables
        .litellm_accessgrouptable()
        .find_by_id(access_group_id)
        .await
        .expect("the access group query runs")
}

async fn agent_groups<C: GenericClient + Sync>(
    tables: &PgAccessGroupTables<'_, C>,
    agent_id: &str,
) -> Vec<String> {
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
    let created = write
        .create(&request, Some("creator".to_owned()))
        .await
        .expect("the group creates");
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

    let client = database.client().await;
    let tables = PgAccessGroupTables { client: &client };
    assert_eq!(
        stored_group(&tables, &created.access_group_id).await,
        Some(created.clone())
    );
    assert!(
        team_groups(&tables, "t1")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        team_groups(&tables, "t2")
            .await
            .contains(&created.access_group_id)
    );
    assert!(team_groups(&tables, "t3").await.is_empty());
    assert!(
        key_groups(&tables, "k1")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        key_groups(&tables, "k2")
            .await
            .contains(&created.access_group_id)
    );
    assert!(key_groups(&tables, "k3").await.is_empty());

    database
        .execute(
            r#"UPDATE "LiteLLM_AccessGroupTable" SET "updated_at" = TIMESTAMP '2000-01-01 00:00:00' WHERE "access_group_id" = $1"#,
            &[&created.access_group_id],
        )
        .await;
    let mut fields = BTreeSet::new();
    for name in [
        "access_group_name",
        "description",
        "assigned_team_ids",
        "assigned_key_ids",
    ] {
        fields.insert(name.to_owned());
    }
    let update = AccessGroupUpdateRequest {
        access_group_name: Some("renamed".to_owned()),
        description: None,
        assigned_team_ids: Some(vec!["t2".to_owned(), "t3".to_owned()]),
        assigned_key_ids: Some(vec!["k3".to_owned()]),
        fields_set: fields,
        ..AccessGroupUpdateRequest::default()
    };
    let updated = write
        .update(&created.access_group_id, &update, Some("editor".to_owned()))
        .await
        .expect("the group updates");
    assert_eq!(updated.access_group_name, "renamed");
    assert_eq!(updated.description, None);
    assert_eq!(updated.updated_by.as_deref(), Some("editor"));
    assert_eq!(updated.created_at, created.created_at);
    assert!(updated.updated_at > seeded_at());
    assert_eq!(
        stored_group(&tables, &created.access_group_id).await,
        Some(updated.clone())
    );
    assert!(
        !team_groups(&tables, "t1")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        team_groups(&tables, "t2")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        team_groups(&tables, "t3")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        !key_groups(&tables, "k1")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        !key_groups(&tables, "k2")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        key_groups(&tables, "k3")
            .await
            .contains(&created.access_group_id)
    );

    let agent_access = vec![created.access_group_id.clone()];
    let parameters: [&(dyn ToSql + Sync); 1] = [&agent_access];
    database
        .execute(
            r#"INSERT INTO "LiteLLM_AgentsTable" ("agent_id", "agent_name", "agent_card_params", "created_by", "updated_by", "access_group_ids") VALUES ('agent-a', 'agent-a', '{}', 'seed', 'seed', $1)"#,
            &parameters,
        )
        .await;
    write
        .delete(&created.access_group_id)
        .await
        .expect("the group deletes");
    assert_eq!(stored_group(&tables, &created.access_group_id).await, None);
    assert!(
        !team_groups(&tables, "t2")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        !team_groups(&tables, "t3")
            .await
            .contains(&created.access_group_id)
    );
    assert!(
        !key_groups(&tables, "k3")
            .await
            .contains(&created.access_group_id)
    );
    assert!(agent_groups(&tables, "agent-a").await.is_empty());

    let missing_update = write
        .update("absent", &update, None)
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
    let client = database.client().await;
    let tables = PgAccessGroupTables { client: &client };
    let committed = tables
        .litellm_accessgrouptable()
        .find_by_name("cache-fails")
        .await
        .expect("the name query runs")
        .expect("the committed row");
    let committed_id = committed.access_group_id.clone();
    assert!(team_groups(&tables, "t1").await.contains(&committed_id));
    assert!(key_groups(&tables, "k1").await.contains(&committed_id));

    let before_team = team_groups(&tables, "t1").await;
    let before_key = key_groups(&tables, "k1").await;
    let write = PostgresAccessGroupWrite {
        store: store(database),
        effects: TestEffects::with(Failure::AddKeys),
    };
    let rollback_request = create_request("tx-fails", &["t1"], &["k1"]);
    let error = write
        .create(&rollback_request, Some("creator".to_owned()))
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
    assert_eq!(team_groups(&tables, "t1").await, before_team);
    assert_eq!(key_groups(&tables, "k1").await, before_key);

    let write = PostgresAccessGroupWrite {
        store: store(database),
        effects: TestEffects::with(Failure::DetachAgents),
    };
    let error = write
        .delete(&committed_id)
        .await
        .expect_err("the agent detach fails");
    assert_eq!(error.to_string(), "agent detach failed");
    assert!(stored_group(&tables, &committed_id).await.is_some());
    assert!(team_groups(&tables, "t1").await.contains(&committed_id));
    assert!(key_groups(&tables, "k1").await.contains(&committed_id));

    let write = PostgresAccessGroupWrite {
        store: store(database),
        effects: TestEffects::with(Failure::Invalidate),
    };
    let error = write
        .delete(&committed_id)
        .await
        .expect_err("the invalidation fails after the commit");
    assert_eq!(error.to_string(), "invalidate failed");
    assert_eq!(write.effects.calls(), vec!["invalidate_group"]);
    assert_eq!(stored_group(&tables, &committed_id).await, None);
    assert!(!team_groups(&tables, "t1").await.contains(&committed_id));
    assert!(!key_groups(&tables, "k1").await.contains(&committed_id));
}

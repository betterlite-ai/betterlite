use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{StoreAnswer, TeamStore, TeamStoreError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::team_rows::decoder::parse_data;
use betterlite_server_management::member_router_writes::dependencies::DependencyObjectRows;
use deadpool_postgres::GenericClient;
use tokio::sync::{mpsc, oneshot};

use super::member_rows::Rows;

type StoredRow = StoreAnswer<Option<JsonData>>;

#[async_trait]
pub(super) trait MemberRows: DependencyObjectRows {
    async fn group(&self, id: &str) -> StoredRow;
}

#[async_trait]
impl<Client: GenericClient + Sync> MemberRows for Rows<'_, Client> {
    async fn group(&self, id: &str) -> StoredRow {
        // AccessGroupTable defaults absent list columns to empty lists, but rejects SQL nulls.
        let sql = r#"SELECT jsonb_strip_nulls(to_jsonb(g))::text FROM "LiteLLM_AccessGroupTable" g WHERE access_group_id=$1"#;
        let failure =
            |driver| TeamStoreError::Read(Box::new(AuthReadError::Repository(backend(driver))));
        let Some(row) = self.0.query_opt(sql, &[&id]).await.map_err(failure)? else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(failure)?;
        parse_data(text.as_bytes())
            .map(Some)
            .map_err(|error| TeamStoreError::Row(Box::new(error)))
    }
}

// TeamLookup requires a 'static store, so only cache misses go back to the future borrowing the transaction.
pub(super) struct Miss {
    id: String,
    reply: oneshot::Sender<StoredRow>,
}

struct Groups {
    teams: Arc<dyn TeamStore>,
    requests: mpsc::Sender<Miss>,
}

#[async_trait]
impl TeamStore for Groups {
    async fn find_team(&self, team_id: &str, use_writer: bool) -> StoredRow {
        self.teams.find_team(team_id, use_writer).await
    }

    async fn find_by_alias(&self, team_alias: &str) -> StoreAnswer<Vec<JsonData>> {
        self.teams.find_by_alias(team_alias).await
    }

    async fn find_access_group(&self, access_group_id: &str, _use_writer: bool) -> StoredRow {
        let (reply, result) = oneshot::channel();
        let miss = Miss {
            id: access_group_id.to_owned(),
            reply,
        };
        let unavailable =
            || TeamStoreError::Read(Box::new(AuthReadError::Repository(DbError::NoDbConnected)));
        self.requests
            .send(miss)
            .await
            .map_err(|_closed| unavailable())?;
        result.await.map_err(|_closed| unavailable())?
    }
}

pub(super) fn scoped_lookup(shared: &TeamLookup) -> (TeamLookup, mpsc::Receiver<Miss>) {
    let (requests, misses) = mpsc::channel(1);
    let database = shared.database.as_ref().map(|db| TeamDatabase {
        store: Arc::new(Groups {
            teams: Arc::clone(&db.store),
            requests,
        }),
        permission_reader: Arc::clone(&db.permission_reader),
        permission_writer: Arc::clone(&db.permission_writer),
    });
    let lookup = TeamLookup {
        database,
        cache: Arc::clone(&shared.cache),
        permission_cache: Arc::clone(&shared.permission_cache),
        provisioner: shared.provisioner.clone(),
        cadence: Arc::clone(&shared.cadence),
        in_memory_ttl: shared.in_memory_ttl,
    };
    (lookup, misses)
}

pub(super) async fn serve_misses(rows: &dyn MemberRows, mut misses: mpsc::Receiver<Miss>) {
    while let Some(miss) = misses.recv().await {
        if miss.reply.send(rows.group(&miss.id).await).is_err() {
            break;
        }
    }
}

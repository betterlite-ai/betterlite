use std::convert::Infallible;
use std::sync::Arc;

use betterlite_auth::agent_permission_handler::reads::AgentTableReads;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;

// Prisma's find_many(where={"agent_access_groups": {"hasSome": groups}}) is array overlap, so one shared name matches
const AGENT_IDS_BY_ACCESS_GROUP: &str =
    r#"SELECT "agent_id" FROM "LiteLLM_AgentsTable" WHERE "agent_access_groups" && $1::text[]"#;

// B4779's AgentsRepository read over prisma_client; shared.db is the writer until B10363 routes server reads
#[derive(Clone)]
pub struct ServerAgentTable {
    pub database: Option<Arc<PostgresStore>>,
}

impl AgentTableReads for ServerAgentTable {
    fn has_database(&self) -> bool {
        self.database.is_some()
    }

    // use_writer=check_db_only picks the writer, and the one store here is the writer
    async fn agent_ids_with_access_groups(
        &self,
        groups: &[String],
        _check_db_only: bool,
    ) -> Result<Vec<String>, DbError> {
        let Some(store) = self.database.as_ref() else {
            return Ok(Vec::new());
        };
        let client = store.session().await?;
        let names = groups.to_vec();
        let rows = client
            .query(AGENT_IDS_BY_ACCESS_GROUP, &[&names])
            .await
            .map_err(backend::<Infallible>)?;
        rows.iter()
            .map(|row| row.try_get::<_, String>(0).map_err(backend))
            .collect()
    }
}

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::agents::AgentResponse;
use betterlite_db::auxiliary_repository::bindings::AgentsTable;
use betterlite_db::auxiliary_repository::repository::TableBinding as _;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::{TokenDecodeError, decode_token_record};
use betterlite_db::postgres_store::diagnostics::DriverError;
use betterlite_db::postgres_store::repository::Repository;
use betterlite_db::postgres_store::rows::{
    FindMany, Key, KeyAction, KeyColumn, Query, RowCodec, Table,
};
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::Client;
use secrecy::ExposeSecret as _;
use tokio_postgres::Row;

use super::{AgentKeyRow, AgentReadError, AgentReads, AgentSpendRow};
use crate::agent_rows::AGENT_SELECT_SQL;
use crate::agent_rows::codec::{AgentRowCodec, RowDecodeError, StoredAgent};

const KEY_SELECT_SQL: &str = "SELECT \"agent_id\", \"token\", \"key_alias\", \"key_name\" FROM \"LiteLLM_VerificationToken\" WHERE \"agent_id\" = ANY($1::text[])";

// The server's store when a database is configured; every read answers the empty result before any SQL.
pub struct PgAgentReads {
    pub store: Option<Arc<PostgresStore>>,
}

#[async_trait]
impl AgentReads for PgAgentReads {
    fn has_database(&self) -> bool {
        self.store.is_some()
    }

    async fn spend_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentSpendRow>, AgentReadError> {
        let table = AgentSpendTable {
            sql: spend_select_sql(),
        };
        self.find_many(agent_ids, table).await
    }

    async fn key_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentKeyRow>, AgentReadError> {
        self.find_many(agent_ids, AgentKeyTable).await
    }

    async fn agent_row(&self, agent_id: &str) -> Result<Option<AgentResponse>, AgentReadError> {
        let found = self.stored_agent(agent_id).await?;
        Ok(found.map(|stored| stored.agent))
    }
}

impl PgAgentReads {
    // agents_table.find_unique with the raw columns too, since the kill switch route parses the stored JSON itself
    pub async fn stored_agent(
        &self,
        agent_id: &str,
    ) -> Result<Option<StoredAgent>, AgentReadError> {
        let client = self.session().await?;
        let statement = format!("{AGENT_SELECT_SQL} WHERE a.agent_id = $1");
        let found = client
            .query_opt(&statement, &[&agent_id])
            .await
            .map_err(|source| AgentReadError::Database {
                detail: source.to_string(),
            })?;
        let Some(row) = found else {
            return Ok(None);
        };
        AgentRowCodec
            .decode(&row)
            .map_err(|source| row_error(&source))
    }

    async fn session(&self) -> Result<Client, AgentReadError> {
        let store = self.store.as_deref().ok_or_else(no_database)?;
        store
            .session()
            .await
            .map_err(|source| AgentReadError::Database {
                detail: source.to_string(),
            })
    }

    // One `= ANY($1)` read over the table, answered empty before any SQL for an empty id list.
    async fn find_many<T>(
        &self,
        agent_ids: &[String],
        table: T,
    ) -> Result<Vec<T::Model>, AgentReadError>
    where
        T: Table + Send + Sync,
        T::Column: Send + Sync,
        T::Data: Sync,
        T::Filter: Sync,
        T::Order: Sync,
    {
        if agent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.session().await?;
        Repository {
            client: Some(&client),
            table,
        }
        .find_many_in(KeyColumn::Id, agent_ids.to_vec())
        .await
        .map_err(|source| AgentReadError::Database {
            detail: source.to_string(),
        })
    }
}

fn no_database() -> AgentReadError {
    AgentReadError::Database {
        detail: String::from("no database is connected"),
    }
}

fn row_error(source: &RowDecodeError) -> AgentReadError {
    AgentReadError::Database {
        detail: source.to_string(),
    }
}

fn spend_select_sql() -> String {
    format!(
        "SELECT \"agent_id\", \"spend\" FROM \"{}\" WHERE \"agent_id\" = ANY($1::text[])",
        AgentsTable::TABLE
    )
}

const fn query_for(sql: &str) -> Query<'_> {
    Query {
        sql,
        parameters: Vec::new(),
    }
}

struct AgentSpendTable {
    sql: String,
}

#[derive(Debug, thiserror::Error)]
enum SpendRowError {
    #[error("the agent id column is unreadable")]
    AgentId(#[source] DriverError),
    #[error("the agent spend column is unreadable")]
    Spend(#[source] DriverError),
}

impl RowCodec for AgentSpendTable {
    type Model = AgentSpendRow;
    type Error = SpendRowError;

    fn decode(&self, row: &Row) -> Result<Option<AgentSpendRow>, SpendRowError> {
        let agent_id: String = row
            .try_get("agent_id")
            .map_err(|source| SpendRowError::AgentId(DriverError { driver: source }))?;
        let spend: f64 = row
            .try_get("spend")
            .map_err(|source| SpendRowError::Spend(DriverError { driver: source }))?;
        Ok(Some(AgentSpendRow { agent_id, spend }))
    }
}

impl Table for AgentSpendTable {
    type Column = Infallible;
    type Filter = Infallible;
    type Order = Infallible;
    type Data = ();

    fn keyed<'query>(
        &'query self,
        _action: KeyAction<'query, ()>,
        _key: Key<'query, Infallible>,
    ) -> Query<'query> {
        query_for(&self.sql)
    }

    fn list<'query>(
        &'query self,
        _options: FindMany<'query, Infallible, Infallible>,
    ) -> Query<'query> {
        query_for(&self.sql)
    }

    fn insert<'query>(&'query self, _data: &'query ()) -> Query<'query> {
        query_for(&self.sql)
    }

    fn count<'query>(&'query self, _filter: Option<&'query [Infallible]>) -> Query<'query> {
        query_for(&self.sql)
    }

    fn membership(&self, _column: KeyColumn<Infallible>) -> &str {
        &self.sql
    }
}

struct AgentKeyTable;

#[derive(Debug, thiserror::Error)]
enum KeyRowError {
    #[error("an agent key column is unreadable")]
    Column(#[source] DriverError),
    #[error("the agent key projection could not be written")]
    Projection(#[source] serde_json::Error),
    #[error("the agent key row is unreadable")]
    Record(#[source] TokenDecodeError),
}

impl RowCodec for AgentKeyTable {
    type Model = AgentKeyRow;
    type Error = KeyRowError;

    fn decode(&self, row: &Row) -> Result<Option<AgentKeyRow>, KeyRowError> {
        let agent_id: Option<String> = row
            .try_get("agent_id")
            .map_err(|source| KeyRowError::Column(DriverError { driver: source }))?;
        let token: Option<String> = row
            .try_get("token")
            .map_err(|source| KeyRowError::Column(DriverError { driver: source }))?;
        let key_alias: Option<String> = row
            .try_get("key_alias")
            .map_err(|source| KeyRowError::Column(DriverError { driver: source }))?;
        let key_name: Option<String> = row
            .try_get("key_name")
            .map_err(|source| KeyRowError::Column(DriverError { driver: source }))?;
        let fields = BTreeMap::from([
            ("agent_id", agent_id.as_deref()),
            ("token", token.as_deref()),
            ("key_alias", key_alias.as_deref()),
            ("key_name", key_name.as_deref()),
        ]);
        let text = serde_json::to_string(&fields).map_err(KeyRowError::Projection)?;
        let stored: LiteLLMVerificationToken =
            decode_token_record(text.as_bytes()).map_err(KeyRowError::Record)?;
        let (Some(owner), Some(secret)) = (stored.agent_id, stored.token) else {
            return Ok(None);
        };
        Ok(Some(AgentKeyRow {
            agent_id: owner,
            token: secret.expose_secret().to_owned(),
            key_alias: stored.key_alias,
            key_name: stored.key_name,
        }))
    }
}

impl Table for AgentKeyTable {
    type Column = Infallible;
    type Filter = Infallible;
    type Order = Infallible;
    type Data = ();

    fn keyed<'query>(
        &'query self,
        _action: KeyAction<'query, ()>,
        _key: Key<'query, Infallible>,
    ) -> Query<'query> {
        query_for(KEY_SELECT_SQL)
    }

    fn list<'query>(
        &'query self,
        _options: FindMany<'query, Infallible, Infallible>,
    ) -> Query<'query> {
        query_for(KEY_SELECT_SQL)
    }

    fn insert<'query>(&'query self, _data: &'query ()) -> Query<'query> {
        query_for(KEY_SELECT_SQL)
    }

    fn count<'query>(&'query self, _filter: Option<&'query [Infallible]>) -> Query<'query> {
        query_for(KEY_SELECT_SQL)
    }

    fn membership(&self, _column: KeyColumn<Infallible>) -> &str {
        KEY_SELECT_SQL
    }
}

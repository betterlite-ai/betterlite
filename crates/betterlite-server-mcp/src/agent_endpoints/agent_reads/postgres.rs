use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse;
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
use secrecy::ExposeSecret as _;
use tokio_postgres::Row;

use super::{AgentKeyRow, AgentReadError, AgentReads, AgentSpendRow};
use crate::agent_rows::AGENT_SELECT_SQL;
use crate::agent_rows::codec::{AgentRowCodec, RowDecodeError};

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
        if agent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let store = self.store.as_deref().ok_or_else(no_database)?;
        let client = store
            .session()
            .await
            .map_err(|source| AgentReadError::Database {
                detail: source.to_string(),
            })?;
        let table = AgentSpendTable {
            sql: spend_select_sql(),
        };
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

    async fn key_rows(&self, agent_ids: &[String]) -> Result<Vec<AgentKeyRow>, AgentReadError> {
        if agent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let store = self.store.as_deref().ok_or_else(no_database)?;
        let client = store
            .session()
            .await
            .map_err(|source| AgentReadError::Database {
                detail: source.to_string(),
            })?;
        Repository {
            client: Some(&client),
            table: AgentKeyTable,
        }
        .find_many_in(KeyColumn::Id, agent_ids.to_vec())
        .await
        .map_err(|source| AgentReadError::Database {
            detail: source.to_string(),
        })
    }

    async fn agent_row(&self, agent_id: &str) -> Result<Option<AgentResponse>, AgentReadError> {
        let store = self.store.as_deref().ok_or_else(no_database)?;
        let client = store
            .session()
            .await
            .map_err(|source| AgentReadError::Database {
                detail: source.to_string(),
            })?;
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
        let decoded = AgentRowCodec.decode(&row).map_err(row_error)?;
        Ok(decoded.map(|stored| stored.agent))
    }
}

fn no_database() -> AgentReadError {
    AgentReadError::Database {
        detail: String::from("no database is connected"),
    }
}

fn row_error(source: RowDecodeError) -> AgentReadError {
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
        Query {
            sql: &self.sql,
            parameters: Vec::new(),
        }
    }

    fn list<'query>(
        &'query self,
        _options: FindMany<'query, Infallible, Infallible>,
    ) -> Query<'query> {
        Query {
            sql: &self.sql,
            parameters: Vec::new(),
        }
    }

    fn insert<'query>(&'query self, _data: &'query ()) -> Query<'query> {
        Query {
            sql: &self.sql,
            parameters: Vec::new(),
        }
    }

    fn count<'query>(&'query self, _filter: Option<&'query [Infallible]>) -> Query<'query> {
        Query {
            sql: &self.sql,
            parameters: Vec::new(),
        }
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
        let agent_id: Option<String> = row.try_get("agent_id").map_err(column)?;
        let token: Option<String> = row.try_get("token").map_err(column)?;
        let key_alias: Option<String> = row.try_get("key_alias").map_err(column)?;
        let key_name: Option<String> = row.try_get("key_name").map_err(column)?;
        let fields = BTreeMap::from([
            ("agent_id", agent_id.as_deref()),
            ("token", token.as_deref()),
            ("key_alias", key_alias.as_deref()),
            ("key_name", key_name.as_deref()),
        ]);
        let text = serde_json::to_string(&fields).map_err(KeyRowError::Projection)?;
        let stored: LiteLLMVerificationToken =
            decode_token_record(text.as_bytes()).map_err(KeyRowError::Record)?;
        let (Some(agent_id), Some(token)) = (stored.agent_id, stored.token) else {
            return Ok(None);
        };
        Ok(Some(AgentKeyRow {
            agent_id,
            token: token.expose_secret().to_owned(),
            key_alias: stored.key_alias,
            key_name: stored.key_name,
        }))
    }
}

fn column(source: tokio_postgres::Error) -> KeyRowError {
    KeyRowError::Column(DriverError { driver: source })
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
        Query {
            sql: KEY_SELECT_SQL,
            parameters: Vec::new(),
        }
    }

    fn list<'query>(
        &'query self,
        _options: FindMany<'query, Infallible, Infallible>,
    ) -> Query<'query> {
        Query {
            sql: KEY_SELECT_SQL,
            parameters: Vec::new(),
        }
    }

    fn insert<'query>(&'query self, _data: &'query ()) -> Query<'query> {
        Query {
            sql: KEY_SELECT_SQL,
            parameters: Vec::new(),
        }
    }

    fn count<'query>(&'query self, _filter: Option<&'query [Infallible]>) -> Query<'query> {
        Query {
            sql: KEY_SELECT_SQL,
            parameters: Vec::new(),
        }
    }

    fn membership(&self, _column: KeyColumn<Infallible>) -> &str {
        KEY_SELECT_SQL
    }
}

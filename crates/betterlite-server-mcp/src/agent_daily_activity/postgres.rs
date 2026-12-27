use std::convert::Infallible;

use betterlite_db::auxiliary_repository::bindings::AgentsTable;
use betterlite_db::auxiliary_repository::repository::TableBinding as _;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::diagnostics::{DriverError, PoolFailure};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::repository::Repository;
use betterlite_db::postgres_store::rows::{
    FindMany, Key, KeyAction, KeyColumn, Query, RowCodec, Table,
};
use deadpool_postgres::Client;
use tokio_postgres::Row;

use super::ports::{AgentRow, AgentRows, StoreError};

pub struct AgentDatabase {
    pub stores: Option<RoutedStores>,
}

impl AgentDatabase {
    async fn client(&self) -> Result<Client, StoreError> {
        let stores = self.stores.as_ref().ok_or(DbError::NoDbConnected)?;
        let pool = stores
            .read_target()
            .pool
            .as_ref()
            .ok_or(DbError::NoDbConnected)?;
        pool.get().await.map_err(|driver| DbError::Pool {
            source: PoolFailure { driver },
        })
    }
}

impl AgentRows for AgentDatabase {
    async fn all_agents(&self) -> Result<Vec<AgentRow>, StoreError> {
        let client = self.client().await?;
        projection(&client, "").find_many(FindMany::default()).await
    }

    async fn agents_created_by(&self, user_id: &str) -> Result<Vec<AgentRow>, StoreError> {
        let client = self.client().await?;
        let owners = [user_id.to_owned()];
        let options = FindMany {
            filter: Some(&owners),
            order: None,
            skip: None,
            take: None,
        };
        projection(&client, " WHERE created_by = $1")
            .find_many(options)
            .await
    }

    async fn agents_with_ids(&self, agent_ids: &[String]) -> Result<Vec<AgentRow>, StoreError> {
        if agent_ids.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.client().await?;
        projection(&client, " WHERE agent_id = ANY($1::text[])")
            .find_many_in(KeyColumn::Id, agent_ids.to_vec())
            .await
    }
}

struct Projection {
    sql: String,
}

fn projection<'db>(client: &'db Client, clause: &str) -> Repository<'db, Client, Projection> {
    let sql = format!(
        r#"SELECT agent_id, agent_name FROM "{}"{clause}"#,
        AgentsTable::TABLE
    );
    Repository {
        client: Some(client),
        table: Projection { sql },
    }
}

impl RowCodec for Projection {
    type Model = AgentRow;
    type Error = DriverError;
    fn decode(&self, row: &Row) -> Result<Option<Self::Model>, Self::Error> {
        Ok(Some(AgentRow {
            agent_id: row
                .try_get("agent_id")
                .map_err(|driver| DriverError { driver })?,
            agent_name: row
                .try_get("agent_name")
                .map_err(|driver| DriverError { driver })?,
        }))
    }
}

impl Table for Projection {
    type Column = Infallible;
    type Filter = String;
    type Order = Infallible;
    type Data = Infallible;
    fn list<'query>(&'query self, options: FindMany<'query, String, Infallible>) -> Query<'query> {
        let mut query = Query {
            sql: &self.sql,
            parameters: Vec::new(),
        };
        if let Some([owner]) = options.filter {
            query.parameters.push(owner);
        }
        query
    }
    fn membership(&self, _column: KeyColumn<Infallible>) -> &str {
        &self.sql
    }
    fn keyed<'query>(
        &'query self,
        _action: KeyAction<'query, Infallible>,
        _key: Key<'query, Infallible>,
    ) -> Query<'query> {
        self.list(FindMany::default())
    }
    fn insert<'query>(&'query self, data: &'query Infallible) -> Query<'query> {
        match *data {}
    }
    fn count<'query>(&'query self, _filter: Option<&'query [String]>) -> Query<'query> {
        self.list(FindMany::default())
    }
}

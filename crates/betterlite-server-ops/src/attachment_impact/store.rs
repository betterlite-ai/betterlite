use super::{error::AttachmentImpactError, estimate::AttachmentImpact, matching::alias_filter};
use betterlite_db::{
    key_repository::table::columns::TokenColumn,
    postgres_store::{errors::backend, rows::Query, session::PostgresStore},
    table_ops::TableSettings,
};
use deadpool_postgres::Client;
use tokio::time::timeout;
use tokio_postgres::types::ToSql;

pub(super) struct Row {
    pub alias: String,
    pub team_id: Option<String>,
    pub metadata: Option<String>,
}

const KEYS: &str = r#"SELECT key_alias, team_id, metadata::text FROM "LiteLLM_VerificationToken""#;
const TEAMS: &str = r#"SELECT team_alias, team_id, metadata::text FROM "LiteLLM_TeamTable""#;

// The repository equality filters cannot express these ordered reads. Only project the preview columns.
async fn read(
    store: &PostgresStore,
    query: Query<'_>,
    settings: TableSettings,
) -> Result<Vec<Row>, AttachmentImpactError> {
    let sql = format!("{} ORDER BY created_at DESC LIMIT $1", query.sql);
    let client = timeout(settings.acquire_timeout, store.session())
        .await
        .map_err(|source| AttachmentImpactError::Timeout {
            operation: "acquire",
            deadline: settings.acquire_timeout,
            source,
        })??;
    let outcome = timeout(
        settings.query_timeout,
        client.query(&sql, &query.parameters),
    )
    .await;
    let records = outcome
        .map_err(|source| {
            // A cancelled query may still be waiting on a lock. Keep it out of the pool.
            drop(Client::take(client));
            AttachmentImpactError::Timeout {
                operation: "query",
                deadline: settings.query_timeout,
                source,
            }
        })?
        .map_err(backend)?;
    let mut result = Vec::with_capacity(records.len());
    for record in records {
        let alias: Option<String> = record.try_get(0).map_err(backend)?;
        result.push(Row {
            alias: alias.unwrap_or_default(),
            team_id: record.try_get(1).map_err(backend)?,
            metadata: record.try_get(2).map_err(backend)?,
        });
    }
    Ok(result)
}

pub(super) enum Selection<'input> {
    AllTeams,
    AllKeys,
    KeysInTeams(&'input [&'input str]),
    KeysByAlias(&'input [String]),
}

impl Selection<'_> {
    pub(super) async fn fetch(
        &self,
        service: &AttachmentImpact,
    ) -> Result<Vec<Row>, AttachmentImpactError> {
        let limit = i64::from(service.row_limit);
        let mut parameters: Vec<&(dyn ToSql + Sync)> = vec![&limit];
        let statement;
        let aliases;
        let (store, sql) = match self {
            Self::AllTeams => (&service.teams, TEAMS),
            Self::AllKeys => (&service.keys, KEYS),
            Self::KeysInTeams(ids) => {
                parameters.push(ids);
                statement = format!("{KEYS} WHERE team_id = ANY($2)");
                (&service.keys, statement.as_str())
            }
            Self::KeysByAlias(patterns) => {
                aliases = alias_filter(TokenColumn::KeyAlias, patterns);
                for values in &aliases.values {
                    parameters.push(values);
                }
                statement = format!("{KEYS} WHERE {}", aliases.condition);
                (&service.keys, statement.as_str())
            }
        };
        read(store, Query { sql, parameters }, service.settings).await
    }
}

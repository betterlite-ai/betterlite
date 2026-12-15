use super::{error::AttachmentImpactError, estimate::AttachmentImpact, matching::alias_filter};
use betterlite_db::{
    key_repository::table::columns::TokenColumn,
    postgres_store::{errors::backend, rows::Query, session::PostgresStore},
};
use tokio_postgres::types::ToSql;

pub(super) struct Row {
    pub alias: String,
    pub team_id: Option<String>,
    pub metadata: Option<String>,
}

const KEYS: &str = r#"SELECT key_alias, team_id, metadata::text FROM "LiteLLM_VerificationToken""#;
const TEAMS: &str = r#"SELECT team_alias, team_id, metadata::text FROM "LiteLLM_TeamTable""#;

// The repository equality filters cannot express these ordered reads. Only project the preview columns.
async fn read(store: &PostgresStore, query: Query<'_>) -> Result<Vec<Row>, AttachmentImpactError> {
    let sql = format!("{} ORDER BY created_at DESC LIMIT $1", query.sql);
    let client = store.session().await?;
    let records = client
        .query(&sql, &query.parameters)
        .await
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

pub(super) async fn all_teams(
    service: &AttachmentImpact,
) -> Result<Vec<Row>, AttachmentImpactError> {
    read(
        &service.teams,
        Query {
            sql: TEAMS,
            parameters: vec![&i64::from(service.row_limit)],
        },
    )
    .await
}

pub(super) async fn all_keys(
    service: &AttachmentImpact,
) -> Result<Vec<Row>, AttachmentImpactError> {
    read(
        &service.keys,
        Query {
            sql: KEYS,
            parameters: vec![&i64::from(service.row_limit)],
        },
    )
    .await
}

pub(super) async fn keys_in_teams(
    service: &AttachmentImpact,
    ids: &[&str],
) -> Result<Vec<Row>, AttachmentImpactError> {
    let query = format!("{KEYS} WHERE team_id = ANY($2)");
    read(
        &service.keys,
        Query {
            sql: &query,
            parameters: vec![&i64::from(service.row_limit), &ids],
        },
    )
    .await
}

pub(super) async fn keys_by_alias(
    service: &AttachmentImpact,
    patterns: &[String],
) -> Result<Vec<Row>, AttachmentImpactError> {
    let filter = alias_filter(TokenColumn::KeyAlias, patterns);
    let query = format!("{KEYS} WHERE {}", filter.condition);
    let limit = i64::from(service.row_limit);
    let mut params: Vec<&(dyn ToSql + Sync)> = vec![&limit];
    for values in &filter.values {
        params.push(values);
    }
    read(
        &service.keys,
        Query {
            sql: &query,
            parameters: params,
        },
    )
    .await
}

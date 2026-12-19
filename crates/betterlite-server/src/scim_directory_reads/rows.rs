use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError, decode_team_record};
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_db::user_repository::projection::{UserRecordError, decode_user_record};
use tokio_postgres::types::ToSql;

use betterlite_server_management::scim_projections::error::ProjectionError;

// Prisma orders by the stored column and Postgres puts nulls first on DESC; skip/take become OFFSET/LIMIT
const USERS_SQL: &str = r#"SELECT row_to_json(entry)::text FROM "LiteLLM_UserTable" AS entry ORDER BY entry."created_at" DESC LIMIT $1 OFFSET $2"#;
const USERS_BY_EMAIL_OR_ID_SQL: &str = r#"SELECT row_to_json(entry)::text FROM "LiteLLM_UserTable" AS entry WHERE entry."user_email" = $1 OR entry."user_id" = $1 ORDER BY entry."created_at" DESC LIMIT $2 OFFSET $3"#;
const USERS_BY_EMAIL_SQL: &str = r#"SELECT row_to_json(entry)::text FROM "LiteLLM_UserTable" AS entry WHERE entry."user_email" = $1 ORDER BY entry."created_at" DESC LIMIT $2 OFFSET $3"#;
const USERS_COUNT_SQL: &str = r#"SELECT count(*) FROM "LiteLLM_UserTable" AS entry"#;
const USERS_BY_EMAIL_OR_ID_COUNT_SQL: &str = r#"SELECT count(*) FROM "LiteLLM_UserTable" AS entry WHERE entry."user_email" = $1 OR entry."user_id" = $1"#;
const USERS_BY_EMAIL_COUNT_SQL: &str =
    r#"SELECT count(*) FROM "LiteLLM_UserTable" AS entry WHERE entry."user_email" = $1"#;
const TEAMS_SQL: &str = r#"SELECT row_to_json(team)::text FROM "LiteLLM_TeamTable" AS team ORDER BY team."created_at" DESC LIMIT $1 OFFSET $2"#;
const TEAMS_BY_ALIAS_SQL: &str = r#"SELECT row_to_json(team)::text FROM "LiteLLM_TeamTable" AS team WHERE team."team_alias" = $1 ORDER BY team."created_at" DESC LIMIT $2 OFFSET $3"#;
const TEAMS_COUNT_SQL: &str = r#"SELECT count(*) FROM "LiteLLM_TeamTable" AS team"#;
const TEAMS_BY_ALIAS_COUNT_SQL: &str =
    r#"SELECT count(*) FROM "LiteLLM_TeamTable" AS team WHERE team."team_alias" = $1"#;

// the where-conditions LiteLLM builds for POST /Users/{user_id} lookups, here for the directory's equality filters
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserPredicate {
    Unfiltered,
    EmailOrId(String),
    Email(String),
}

impl UserPredicate {
    const fn page_sql(&self) -> &'static str {
        match self {
            UserPredicate::Unfiltered => USERS_SQL,
            UserPredicate::EmailOrId(_) => USERS_BY_EMAIL_OR_ID_SQL,
            UserPredicate::Email(_) => USERS_BY_EMAIL_SQL,
        }
    }

    const fn count_sql(&self) -> &'static str {
        match self {
            UserPredicate::Unfiltered => USERS_COUNT_SQL,
            UserPredicate::EmailOrId(_) => USERS_BY_EMAIL_OR_ID_COUNT_SQL,
            UserPredicate::Email(_) => USERS_BY_EMAIL_COUNT_SQL,
        }
    }

    const fn value(&self) -> Option<&String> {
        match self {
            UserPredicate::Unfiltered => None,
            UserPredicate::EmailOrId(value) | UserPredicate::Email(value) => Some(value),
        }
    }
}

fn query_failure(driver: tokio_postgres::Error) -> ProjectionError {
    ProjectionError::Database {
        source: backend(driver),
    }
}

pub(super) const fn user_record_failure(source: UserRecordError) -> ProjectionError {
    ProjectionError::UserQuery {
        source: DbError::InvalidRecord {
            source: RowDecodeError::User { source },
        },
    }
}

pub(super) const fn team_record_failure(source: TeamRecordError) -> ProjectionError {
    ProjectionError::TeamQuery {
        source: TeamQueryError::Record { source },
    }
}

async fn page_texts(
    store: &PostgresStore,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<String>, ProjectionError> {
    let client = store.session().await?;
    let rows = client.query(sql, params).await.map_err(query_failure)?;
    let mut texts = Vec::with_capacity(rows.len());
    for row in &rows {
        texts.push(row.try_get::<_, String>(0).map_err(query_failure)?);
    }
    Ok(texts)
}

async fn count_rows(
    store: &PostgresStore,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<i64, ProjectionError> {
    let client = store.session().await?;
    let row = client.query_one(sql, params).await.map_err(query_failure)?;
    row.try_get(0).map_err(query_failure)
}

fn decode_users(texts: Vec<String>) -> Result<Vec<LiteLLMUserTable>, ProjectionError> {
    let mut users = Vec::with_capacity(texts.len());
    for text in &texts {
        let Some(mut user) = decode_user_record(text.as_bytes()).map_err(user_record_failure)?
        else {
            continue;
        };
        user.created_at = user
            .created_at
            .map(|time| Timestamp::Aware(time.utc().fixed_offset()));
        user.updated_at = user
            .updated_at
            .map(|time| Timestamp::Aware(time.utc().fixed_offset()));
        users.push(user);
    }
    Ok(users)
}

pub async fn users_page(
    store: &PostgresStore,
    predicate: &UserPredicate,
    offset: i64,
    limit: i64,
) -> Result<Vec<LiteLLMUserTable>, ProjectionError> {
    let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
    if let Some(value) = predicate.value() {
        params.push(value);
    }
    params.push(&limit);
    params.push(&offset);
    let texts = page_texts(store, predicate.page_sql(), &params).await?;
    decode_users(texts)
}

pub async fn users_count(
    store: &PostgresStore,
    predicate: &UserPredicate,
) -> Result<i64, ProjectionError> {
    let mut params: Vec<&(dyn ToSql + Sync)> = Vec::new();
    if let Some(value) = predicate.value() {
        params.push(value);
    }
    count_rows(store, predicate.count_sql(), &params).await
}

pub async fn teams_page(
    store: &PostgresStore,
    team_alias: Option<&str>,
    offset: i64,
    limit: i64,
) -> Result<Vec<LiteLLMTeamTable>, ProjectionError> {
    let texts = match team_alias {
        Some(alias) => page_texts(store, TEAMS_BY_ALIAS_SQL, &[&alias, &limit, &offset]).await?,
        None => page_texts(store, TEAMS_SQL, &[&limit, &offset]).await?,
    };
    let mut teams = Vec::with_capacity(texts.len());
    for text in &texts {
        let record = TeamRecord::parse(text.as_bytes()).map_err(team_record_failure)?;
        let Some(mut team) = decode_team_record(record.as_ref()).map_err(team_record_failure)?
        else {
            continue;
        };
        team.fields.created_at = team
            .fields
            .created_at
            .map(|time| Timestamp::Aware(time.utc().fixed_offset()));
        team.fields.updated_at = team
            .fields
            .updated_at
            .map(|time| Timestamp::Aware(time.utc().fixed_offset()));
        teams.push(team);
    }
    Ok(teams)
}

pub async fn teams_count(
    store: &PostgresStore,
    team_alias: Option<&str>,
) -> Result<i64, ProjectionError> {
    if let Some(alias) = team_alias {
        return count_rows(store, TEAMS_BY_ALIAS_COUNT_SQL, &[&alias]).await;
    }
    count_rows(store, TEAMS_COUNT_SQL, &[]).await
}

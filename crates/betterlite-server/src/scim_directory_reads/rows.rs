use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError, decode_team_record};
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_db::user_repository::projection::{UserRecordError, decode_user_record};
use tokio_postgres::Row;

use crate::scim_projections::error::ProjectionError;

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

fn query_failure(driver: tokio_postgres::Error) -> ProjectionError {
    ProjectionError::Database {
        source: backend(driver),
    }
}

fn user_record_failure(source: UserRecordError) -> ProjectionError {
    ProjectionError::UserQuery {
        source: DbError::InvalidRecord {
            source: RowDecodeError::User { source },
        },
    }
}

fn team_record_failure(source: TeamRecordError) -> ProjectionError {
    ProjectionError::TeamQuery {
        source: TeamQueryError::Record { source },
    }
}

fn decode_user(row: &Row) -> Result<Option<LiteLLMUserTable>, ProjectionError> {
    let text: String = row.try_get(0).map_err(query_failure)?;
    decode_user_record(text.as_bytes()).map_err(user_record_failure)
}

fn decode_team(row: &Row) -> Result<Option<LiteLLMTeamTable>, ProjectionError> {
    let text: String = row.try_get(0).map_err(query_failure)?;
    let record = TeamRecord::parse(text.as_bytes()).map_err(team_record_failure)?;
    decode_team_record(record.as_ref()).map_err(team_record_failure)
}

// Prisma hands LiteLLM every stored time as UTC, whatever the column type
pub fn as_utc(times: [&mut Option<Timestamp>; 2]) {
    for time in times.into_iter().flatten() {
        *time = Timestamp::Aware(time.utc().fixed_offset());
    }
}

pub async fn users_page(
    store: &PostgresStore,
    predicate: &UserPredicate,
    offset: i64,
    limit: i64,
) -> Result<Vec<LiteLLMUserTable>, ProjectionError> {
    let client = store.session().await?;
    let rows = match predicate {
        UserPredicate::Unfiltered => client.query(USERS_SQL, &[&limit, &offset]).await,
        UserPredicate::EmailOrId(value) => {
            client
                .query(USERS_BY_EMAIL_OR_ID_SQL, &[value, &limit, &offset])
                .await
        }
        UserPredicate::Email(value) => {
            client
                .query(USERS_BY_EMAIL_SQL, &[value, &limit, &offset])
                .await
        }
    }
    .map_err(query_failure)?;
    let mut users = Vec::new();
    for row in &rows {
        users.extend(decode_user(row)?);
    }
    Ok(users)
}

pub async fn users_count(
    store: &PostgresStore,
    predicate: &UserPredicate,
) -> Result<i64, ProjectionError> {
    let client = store.session().await?;
    let row = match predicate {
        UserPredicate::Unfiltered => client.query_one(USERS_COUNT_SQL, &[]).await,
        UserPredicate::EmailOrId(value) => {
            client
                .query_one(USERS_BY_EMAIL_OR_ID_COUNT_SQL, &[value])
                .await
        }
        UserPredicate::Email(value) => client.query_one(USERS_BY_EMAIL_COUNT_SQL, &[value]).await,
    }
    .map_err(query_failure)?;
    row.try_get::<_, i64>(0).map_err(query_failure)
}

pub async fn teams_page(
    store: &PostgresStore,
    team_alias: Option<&str>,
    offset: i64,
    limit: i64,
) -> Result<Vec<LiteLLMTeamTable>, ProjectionError> {
    let client = store.session().await?;
    let rows = match team_alias {
        Some(alias) => {
            client
                .query(TEAMS_BY_ALIAS_SQL, &[&alias, &limit, &offset])
                .await
        }
        None => client.query(TEAMS_SQL, &[&limit, &offset]).await,
    }
    .map_err(query_failure)?;
    let mut teams = Vec::new();
    for row in &rows {
        teams.extend(decode_team(row)?);
    }
    Ok(teams)
}

pub async fn teams_count(
    store: &PostgresStore,
    team_alias: Option<&str>,
) -> Result<i64, ProjectionError> {
    let client = store.session().await?;
    let row = match team_alias {
        Some(alias) => client.query_one(TEAMS_BY_ALIAS_COUNT_SQL, &[&alias]).await,
        None => client.query_one(TEAMS_COUNT_SQL, &[]).await,
    }
    .map_err(query_failure)?;
    row.try_get::<_, i64>(0).map_err(query_failure)
}

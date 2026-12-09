use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_repository::TokenModel;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::permission::ObjectPermissionRepository;
use betterlite_db::resource_repository::table::RowWrite;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_redis::config_sync::table_actions::TableActions as _;
use uuid::Uuid;

use crate::tool_policy_routes::error::ToolPolicyError;

const TOKEN_ROW_SQL: &str = r#"SELECT row_to_json(entry)::text FROM "LiteLLM_VerificationToken" AS entry WHERE entry.token = $1"#;
const TOKEN_ATTACH_SQL: &str = r#"UPDATE "LiteLLM_VerificationToken" SET object_permission_id = $2 WHERE token = $1 AND object_permission_id IS NULL"#;
const TEAM_ATTACH_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET object_permission_id = $2 WHERE team_id = $1 AND object_permission_id IS NULL"#;

// LiteLLM's two resolvers take either a team id or a key, so the caller's choice travels as one value.
#[derive(Clone, Copy)]
pub enum Scoped<'scope> {
    Team(&'scope str),
    Key(&'scope str),
}

pub async fn object_permission_id(
    database: &PostgresStore,
    scope: Scoped<'_>,
) -> Result<Option<String>, ToolPolicyError> {
    match scope {
        Scoped::Team(team_id) => team_to_object_permission_id(database, team_id).await,
        Scoped::Key(key) => key_to_object_permission_id(database, key).await,
    }
}

async fn key_to_object_permission_id(
    database: &PostgresStore,
    key: &str,
) -> Result<Option<String>, ToolPolicyError> {
    let hashed = if key.contains("sk-") {
        hash_token(key)
    } else {
        key.to_owned()
    };
    if hashed.is_empty() {
        return Ok(None);
    }
    let Some(token) = read_token(database, &hashed).await? else {
        return Ok(None);
    };
    if let Some(existing) = non_empty(&token.object_permission_id) {
        return Ok(Some(existing.to_owned()));
    }
    let created = create_permission(database).await?;
    if attach_token(database, &hashed, &created).await? {
        return Ok(Some(created));
    }
    delete_permission(database, &created).await?;
    let reloaded = read_token(database, &hashed).await?;
    Ok(reloaded.and_then(|row| non_empty(&row.object_permission_id).map(str::to_owned)))
}

async fn team_to_object_permission_id(
    database: &PostgresStore,
    team_id: &str,
) -> Result<Option<String>, ToolPolicyError> {
    let clean = team_id.trim();
    if clean.is_empty() {
        return Ok(None);
    }
    let repository = TeamRepository {
        database: TeamDatabase {
            db: database,
            writer_db: database,
        },
        use_writer: true,
    };
    let Some(team) = repository.find_by_id(clean).await.map_err(failure)? else {
        return Ok(None);
    };
    if let Some(existing) = non_empty(&team.fields.object_permission_id) {
        return Ok(Some(existing.to_owned()));
    }
    let created = create_permission(database).await?;
    if attach_team(database, clean, &created).await? {
        return Ok(Some(created));
    }
    delete_permission(database, &created).await?;
    let reloaded = repository.find_by_id(clean).await.map_err(failure)?;
    Ok(reloaded.and_then(|row| non_empty(&row.fields.object_permission_id).map(str::to_owned)))
}

async fn read_token(
    database: &PostgresStore,
    hashed: &str,
) -> Result<Option<TokenModel>, ToolPolicyError> {
    let client = database.session().await.map_err(failure)?;
    let row = client
        .query_opt(TOKEN_ROW_SQL, &[&hashed])
        .await
        .map_err(failure)?;
    let Some(found) = row else {
        return Ok(None);
    };
    let text: String = found.try_get(0).map_err(failure)?;
    decode_token_record(text.as_bytes())
        .map(Some)
        .map_err(failure)
}

async fn create_permission(database: &PostgresStore) -> Result<String, ToolPolicyError> {
    let permission_id = Uuid::new_v4().to_string();
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: database,
        reader: database,
        availability: &availability,
    };
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("object_permission_id"),
        JsonData::String(permission_id.clone()),
    );
    fields.insert(String::from("blocked_tools"), JsonData::Array(Vec::new()));
    let table = ObjectPermissionRepository::new(Some(prisma), true)
        .table()
        .map_err(failure)?;
    table.create(RowWrite(fields)).await.map_err(failure)?;
    Ok(permission_id)
}

async fn delete_permission(
    database: &PostgresStore,
    permission_id: &str,
) -> Result<(), ToolPolicyError> {
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: database,
        reader: database,
        availability: &availability,
    };
    let table = ObjectPermissionRepository::new(Some(prisma), true)
        .table()
        .map_err(failure)?;
    table
        .delete(permission_id.to_owned())
        .await
        .map_err(failure)?;
    Ok(())
}

async fn attach_token(
    database: &PostgresStore,
    hashed: &str,
    permission_id: &str,
) -> Result<bool, ToolPolicyError> {
    let client = database.session().await.map_err(failure)?;
    let updated = client
        .execute(TOKEN_ATTACH_SQL, &[&hashed, &permission_id])
        .await
        .map_err(failure)?;
    Ok(updated > 0)
}

async fn attach_team(
    database: &PostgresStore,
    team_id: &str,
    permission_id: &str,
) -> Result<bool, ToolPolicyError> {
    let client = database.session().await.map_err(failure)?;
    let updated = client
        .execute(TEAM_ATTACH_SQL, &[&team_id, &permission_id])
        .await
        .map_err(failure)?;
    Ok(updated > 0)
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|text| !text.is_empty())
}

fn failure(source: impl Display) -> ToolPolicyError {
    ToolPolicyError::Failed {
        detail: source.to_string(),
    }
}

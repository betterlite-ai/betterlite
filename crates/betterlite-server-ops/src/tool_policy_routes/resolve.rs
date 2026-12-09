use std::collections::BTreeMap;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::key_hash::KeyHash;
use betterlite_db::key_repository::VerificationTokenRepository;
use betterlite_db::key_repository::table::{RawTokenRow, TOKEN_TABLE_ATTRIBUTE};
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_db::resource_repository::permission::ObjectPermissionRepository;
use betterlite_db::resource_repository::table::RowWrite;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_redis::config_sync::table_actions::TableActions as _;
use uuid::Uuid;

use crate::tool_policy_routes::error::ToolPolicyError;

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
    let Some(token) = find_token(database, &hashed).await? else {
        return Ok(None);
    };
    if let Some(existing) = permission_field(&token).filter(|text| !text.is_empty()) {
        return Ok(Some(existing));
    }
    if let Some(created) = attach_permission(database, TOKEN_ATTACH_SQL, &hashed).await? {
        return Ok(Some(created));
    }
    let reloaded = find_token(database, &hashed).await?;
    Ok(reloaded.and_then(|row| permission_field(&row)))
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
    let table = repository.table();
    let Some(team) = table.find_unique(clean).await? else {
        return Ok(None);
    };
    let existing = stored_text(team.fields.get("object_permission_id")).unwrap_or_default();
    if !existing.is_empty() {
        return Ok(Some(existing));
    }
    if let Some(created) = attach_permission(database, TEAM_ATTACH_SQL, clean).await? {
        return Ok(Some(created));
    }
    let reloaded = table.find_unique(clean).await?;
    Ok(reloaded.and_then(|row| stored_text(row.fields.get("object_permission_id"))))
}

// LiteLLM allocates the permission before the conditional attach and deletes the loser.
async fn attach_permission(
    database: &PostgresStore,
    attach_sql: &str,
    key: &str,
) -> Result<Option<String>, ToolPolicyError> {
    let created = create_permission(database).await?;
    if attach(database, attach_sql, key, &created).await? {
        return Ok(Some(created));
    }
    delete_permission(database, &created).await?;
    Ok(None)
}

// B722's token repository owns the token read; its raw record keeps a NULL list column out of the model decode.
async fn find_token(
    database: &PostgresStore,
    hashed: &str,
) -> Result<Option<RawTokenRow>, ToolPolicyError> {
    let client = StoreTableClient {
        store: database,
        attributes: &[TOKEN_TABLE_ATTRIBUTE],
    };
    let repository = VerificationTokenRepository {
        database: Some(WriterPinnedClient::Writer(&client)),
    };
    let table = repository.table()?;
    Ok(table.find_unique(&KeyHash::from(hashed)).await?)
}

fn permission_field(row: &RawTokenRow) -> Option<String> {
    let RawTokenRow(JsonData::Object(fields)) = row else {
        return None;
    };
    stored_text(fields.get("object_permission_id"))
}

fn stored_text(value: Option<&JsonData>) -> Option<String> {
    match value {
        Some(JsonData::String(text)) => Some(text.clone()),
        _ => None,
    }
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
    let table = ObjectPermissionRepository::new(Some(prisma), true).table()?;
    table.create(RowWrite(fields)).await?;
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
    let table = ObjectPermissionRepository::new(Some(prisma), true).table()?;
    table.delete(permission_id.to_owned()).await?;
    Ok(())
}

async fn attach(
    database: &PostgresStore,
    sql: &str,
    key: &str,
    permission_id: &str,
) -> Result<bool, ToolPolicyError> {
    let client = database.session().await?;
    let updated = client.execute(sql, &[&key, &permission_id]).await?;
    Ok(updated > 0)
}

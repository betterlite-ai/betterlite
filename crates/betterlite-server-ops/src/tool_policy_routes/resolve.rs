use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::permission::ObjectPermissionRepository;
use betterlite_db::resource_repository::table::RowWrite;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use uuid::Uuid;

use crate::tool_policy_routes::error::ToolPolicyError;

// LiteLLM's resolvers read object_permission_id off the owner row and nothing else, so each lookup projects that column.
const TOKEN_PERMISSION_SQL: &str =
    r#"SELECT "object_permission_id" FROM "LiteLLM_VerificationToken" WHERE "token" = $1"#;
const TEAM_PERMISSION_SQL: &str =
    r#"SELECT "object_permission_id" FROM "LiteLLM_TeamTable" WHERE "team_id" = $1"#;
const TOKEN_ATTACH_SQL: &str = r#"UPDATE "LiteLLM_VerificationToken" SET object_permission_id = $2 WHERE token = $1 AND object_permission_id IS NULL"#;
const TEAM_ATTACH_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET object_permission_id = $2 WHERE team_id = $1 AND object_permission_id IS NULL"#;

// LiteLLM's two resolvers take either a team id or a key, so the caller's choice travels as one value.
#[derive(Clone, Copy)]
pub enum Scoped<'scope> {
    Team(&'scope str),
    Key(&'scope str),
}

pub async fn object_permission_id(
    stores: &RoutedStores,
    scope: Scoped<'_>,
) -> Result<Option<String>, ToolPolicyError> {
    match scope {
        Scoped::Team(team_id) => {
            scoped_permission_id(stores, TEAM_PERMISSION_SQL, TEAM_ATTACH_SQL, team_id.trim()).await
        }
        Scoped::Key(key) => {
            let hashed = if key.contains("sk-") {
                hash_token(key)
            } else {
                key.to_owned()
            };
            scoped_permission_id(stores, TOKEN_PERMISSION_SQL, TOKEN_ATTACH_SQL, &hashed).await
        }
    }
}

// The key and team resolvers differ only in the owner row they read and the value they normalize.
async fn scoped_permission_id(
    stores: &RoutedStores,
    find_sql: &str,
    attach_sql: &str,
    scope_key: &str,
) -> Result<Option<String>, ToolPolicyError> {
    if scope_key.is_empty() {
        return Ok(None);
    }
    // the owner rows come through the routed VerificationTokenRepository and TeamRepository, so both finds read the reader
    let Some(row_permission) = find_permission(stores.read_target(), find_sql, scope_key).await?
    else {
        return Ok(None);
    };
    if let Some(existing) = row_permission.filter(|text| !text.is_empty()) {
        return Ok(Some(existing));
    }
    if let Some(created) = attach_permission(stores, attach_sql, scope_key).await? {
        return Ok(Some(created));
    }
    let reloaded = find_permission(stores.read_target(), find_sql, scope_key).await?;
    Ok(reloaded.flatten())
}

// LiteLLM allocates the permission before the conditional attach and deletes the loser.
async fn attach_permission(
    stores: &RoutedStores,
    attach_sql: &str,
    key: &str,
) -> Result<Option<String>, ToolPolicyError> {
    let created = create_permission(stores).await?;
    if attach(&stores.writer, attach_sql, key, &created).await? {
        return Ok(Some(created));
    }
    delete_permission(stores, &created).await?;
    Ok(None)
}

// A scope row is either absent, present without a permission, or present with the stored id.
async fn find_permission(
    database: &PostgresStore,
    statement: &str,
    key: &str,
) -> Result<Option<Option<String>>, ToolPolicyError> {
    let client = database.session().await?;
    let Some(found) = client
        .query_opt(statement, &[&key])
        .await
        .map_err(backend)?
    else {
        return Ok(None);
    };
    let stored = found
        .try_get::<_, Option<String>>(0_usize)
        .map_err(backend)?;
    Ok(Some(stored))
}

async fn create_permission(stores: &RoutedStores) -> Result<String, ToolPolicyError> {
    let permission_id = Uuid::new_v4().to_string();
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("object_permission_id"),
        JsonData::String(permission_id.clone()),
    );
    fields.insert(String::from("blocked_tools"), JsonData::Array(Vec::new()));
    let table = ObjectPermissionRepository::new(Some(stores.client()), true).table()?;
    table.create(RowWrite(fields)).await?;
    Ok(permission_id)
}

async fn delete_permission(
    stores: &RoutedStores,
    permission_id: &str,
) -> Result<(), ToolPolicyError> {
    let table = ObjectPermissionRepository::new(Some(stores.client()), true).table()?;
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

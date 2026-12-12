use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::columns::TokenSqlType;
use betterlite_db::key_user_writes::columns::UserWrite;
use betterlite_db::postgres_store::session::PostgresStore;

use crate::key_patch_fields::Row;

use super::effects::SnapshotUser;
use super::error::BulkError;

pub async fn snapshot(store: &PostgresStore) -> Result<Vec<SnapshotUser>, BulkError> {
    let session = store.session().await?;
    let rows = session
        .query(
            r#"SELECT "user_id", "user_email" FROM "LiteLLM_UserTable" ORDER BY "created_at" DESC"#,
            &[],
        )
        .await?;
    rows.into_iter()
        .map(|row| {
            Ok(SnapshotUser {
                user_id: row.try_get("user_id")?,
                user_email: row.try_get("user_email")?,
            })
        })
        .collect()
}

pub async fn update_all(
    store: &PostgresStore,
    columns: &UserWrite,
    patch: &Row,
) -> Result<(), BulkError> {
    if columns.0.is_empty() {
        return Ok(());
    }
    let names = columns
        .0
        .keys()
        .map(|column| format!("\"{}\"", column.definition().name))
        .collect::<Vec<_>>()
        .join(", ");
    let encoded = encode_patch(columns, patch)?;
    let query = format!(
        r#"UPDATE "LiteLLM_UserTable" SET ({names}) = (SELECT {names} FROM jsonb_populate_record(NULL::"LiteLLM_UserTable", $1::text::jsonb)), "updated_at" = now()"#
    );
    let session = store.session().await?;
    session.execute(&query, &[&encoded]).await?;
    Ok(())
}

fn encode_patch(columns: &UserWrite, patch: &Row) -> Result<String, BulkError> {
    for column in columns.0.keys() {
        let definition = column.definition();
        if definition.sql_type == TokenSqlType::Json
            && matches!(
                patch.get(definition.name),
                Some(JsonData::Object(_) | JsonData::Array(_))
            )
        {
            // Prisma's direct update accepts a serialized JSON scalar, not a nested GraphQL object.
            return Err(BulkError::DirectJson {
                field: definition.name,
            });
        }
    }
    let mut payload = patch.clone();
    // Prisma treats the one json.dumps argument as serialized JSON, not a JSON string scalar.
    if let Some(JsonData::String(text)) = patch.get("model_max_budget") {
        payload.insert("model_max_budget".to_owned(), serde_json::from_str(text)?);
    }
    Ok(serde_json::to_string(&payload)?)
}

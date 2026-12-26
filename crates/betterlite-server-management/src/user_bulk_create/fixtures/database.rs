use std::collections::BTreeMap;
use std::convert::Infallible;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_postgres::Row;

use crate::object_permissions::update::set_object_permission;
use crate::user_bulk_create::ports::Identity;

use super::types::FixtureError;

pub const SCHEMA: &str = include_str!("schema.sql");
pub const AUDIT_ROWS: &str = r#"SELECT row_to_json(u)::text FROM "LiteLLM_UserTable" u WHERE user_id = ANY($1::TEXT[]) ORDER BY user_id"#;

pub async fn identities(
    store: &PostgresStore,
    values: &[String],
    emails: bool,
) -> Result<Vec<Identity>, FixtureError> {
    let (sql, selected) = if emails {
        (
            r#"SELECT user_id, user_email FROM "LiteLLM_UserTable" WHERE LOWER(user_email) = ANY($1::TEXT[])"#,
            values
                .iter()
                .map(|value| value.to_lowercase())
                .collect::<Vec<_>>(),
        )
    } else {
        (
            r#"SELECT user_id, user_email FROM "LiteLLM_UserTable" WHERE user_id = ANY($1::TEXT[])"#,
            values.to_vec(),
        )
    };
    query_rows(store, sql, &selected, |row| {
        Ok(Identity {
            user_id: row.try_get(0).map_err(backend::<Infallible>)?,
            user_email: row.try_get(1).map_err(backend::<Infallible>)?,
        })
    })
    .await
}

pub async fn query_rows<T, Decode>(
    store: &PostgresStore,
    sql: &str,
    selected: &[String],
    decode: Decode,
) -> Result<Vec<T>, FixtureError>
where
    Decode: Fn(&Row) -> Result<T, FixtureError>,
{
    let client = store.session().await?;
    let rows = client
        .query(sql, &[&selected])
        .await
        .map_err(backend::<Infallible>)?;
    rows.iter().map(decode).collect()
}

pub async fn permission(
    store: &PostgresStore,
    fields: &mut BTreeMap<String, JsonData>,
) -> Result<(), FixtureError> {
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    set_object_permission(fields, Some(client), &[]).await?;
    Ok(())
}

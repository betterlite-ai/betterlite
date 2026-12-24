use betterlite_core::api::vector_store_registry::repository::{
    PrismaVectorStoreDatabase, TableRow, rows_from_database,
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;

use super::DatabaseObjectRows;
use crate::db_object_sync::ports::DbObjectStoreError;

// _get_vector_stores_from_db and _get_vector_store_indexes_from_db over the startup database, which every sync here holds
pub async fn vector_rows_from_db<Row>(
    rows: &DatabaseObjectRows,
) -> Result<Vec<Row>, DbObjectStoreError>
where
    Row: TableRow,
{
    let database = PrismaVectorStoreDatabase::new(
        Some(rows.database.client()),
        redis_config_change_publisher(None),
    );
    rows_from_database(Some(&database))
        .await
        .map_err(DbObjectStoreError::from)
}

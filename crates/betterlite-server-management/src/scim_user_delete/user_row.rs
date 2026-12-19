use std::panic::Location;

use betterlite_db::postgres_store::repository::Repository;
use betterlite_db::postgres_store::rows::{Key, KeyAction, KeyColumn};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::user_repository::tables::USER_TABLE;

use super::error::{ScimUserDeleteError, ScimUserRowError};

// UserRepository.delete(where={"user_id": user_id}): the deleted row is returned and dropped
pub(super) async fn delete_user_row(
    store: &PostgresStore,
    user_id: &str,
) -> Result<(), ScimUserDeleteError> {
    let client = store
        .session()
        .await
        .map_err(|source| ScimUserDeleteError::UserDelete {
            source: Box::new(ScimUserRowError::Session(source)),
            location: Location::caller(),
        })?;
    let key = Key {
        column: KeyColumn::Id,
        value: &user_id,
    };
    let _deleted = Repository {
        client: Some(&client),
        table: USER_TABLE,
    }
    .by_key(KeyAction::Delete, key)
    .await
    .map_err(|source| ScimUserDeleteError::UserDelete {
        source: Box::new(ScimUserRowError::Delete(source)),
        location: Location::caller(),
    })?;
    Ok(())
}

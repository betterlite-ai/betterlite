use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::key_user_writes::columns::{UserColumn, UserWrite};
use betterlite_db::key_user_writes::{KeyUserWriteError, KeyUserWrites, UserUpdate};
use deadpool_postgres::GenericClient;

use super::identity::SsoUserUpdateData;

// UserRepository(...).update_many(where={"user_id": ...}, data=update_data)
#[async_trait]
pub trait SsoUserWrites: Send + Sync {
    async fn write_update(
        &self,
        user_id: &str,
        data: &SsoUserUpdateData,
    ) -> Result<(), KeyUserWriteError>;
}

#[async_trait]
impl<Client> SsoUserWrites for KeyUserWrites<'_, Client>
where
    Client: GenericClient + Sync,
{
    async fn write_update(
        &self,
        user_id: &str,
        data: &SsoUserUpdateData,
    ) -> Result<(), KeyUserWriteError> {
        let request = UserUpdate {
            user_id: Some(user_id.to_owned()),
            fields: UserWrite::default(),
            update_fields: Some(write_fields(data)),
            custom_update_fields: None,
        };
        self.update_user(&request).await?;
        Ok(())
    }
}

fn write_fields(data: &SsoUserUpdateData) -> UserWrite {
    let mut fields = BTreeMap::new();
    add_field(&mut fields, UserColumn::UserEmail, data.user_email.as_ref());
    add_field(&mut fields, UserColumn::UserAlias, data.user_alias.as_ref());
    add_field(&mut fields, UserColumn::UserRole, data.user_role.as_ref());
    UserWrite(fields)
}

fn add_field(
    fields: &mut BTreeMap<UserColumn, TokenValue>,
    column: UserColumn,
    value: Option<&Option<String>>,
) {
    let Some(value) = value else {
        return;
    };
    let token = match value {
        Some(text) => TokenValue::Text(text.clone()),
        None => TokenValue::Null,
    };
    fields.insert(column, token);
}

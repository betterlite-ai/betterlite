use crate::user_contracts::list::LiteLLMUserTableWithKeyCount;
use crate::user_info::metadata::redact_scim_metadata;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

// B2334 already supplies this wire record, including the zero key-count default.
pub type UserTableWithKeyCount = LiteLLMUserTableWithKeyCount;

#[must_use]
pub fn project(mut user: LiteLLMUserTable, key_count: i64) -> UserTableWithKeyCount {
    user.metadata = redact_scim_metadata(user.metadata.as_ref());
    UserTableWithKeyCount { user, key_count }
}

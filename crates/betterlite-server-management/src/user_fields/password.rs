use std::collections::BTreeMap;

use betterlite_config::sections::password_policy;
use betterlite_db::budget_permission_rows::JsonData;
use secrecy::SecretString;

use crate::password_policy::error::PasswordError;
use crate::password_policy::strength;
use crate::ui_sessions::error::UiSessionError;
use crate::ui_sessions::ports::{BreachScreening, PasswordHashing};

pub const PASSWORD_FIELD: &str = "password";
pub const RESET_REQUIRED_FIELD: &str = "password_reset_required";
pub const LAST_BREACH_CHECK_FIELD: &str = "last_breach_check_at";

pub struct PasswordDeps<'deps> {
    pub policy: &'deps password_policy::Settings,
    pub hashing: &'deps dyn PasswordHashing,
    pub breach: &'deps dyn BreachScreening,
}

#[derive(Debug, thiserror::Error)]
pub enum PasswordFieldError {
    #[error(transparent)]
    Check(#[from] PasswordError),
    #[error("the password field must be a string")]
    NotText,
    #[error(transparent)]
    Hash(#[from] UiSessionError),
}

// _hash_password_in_dict: a present non-null password is checked, hashed and marked for a reset; an empty
// password still reaches the policy and fails it unless the caller prevalidated the batch.
pub async fn hash_password_in_dict(
    deps: &PasswordDeps<'_>,
    data: &mut BTreeMap<String, JsonData>,
    prevalidated: bool,
) -> Result<(), PasswordFieldError> {
    let Some(value) = data.get(PASSWORD_FIELD) else {
        return Ok(());
    };
    let text = match value {
        JsonData::String(text) => text,
        JsonData::Null => return Ok(()),
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) | JsonData::Object(_) => {
            return Err(PasswordFieldError::NotText);
        }
    };
    let password = SecretString::from(text.clone());
    if !prevalidated {
        strength::validate(&password, deps.policy)?;
        deps.breach
            .validate_password_not_breached(&password)
            .await?;
    }
    let hash = deps.hashing.hash_password(&password).await?;
    data.insert(PASSWORD_FIELD.to_owned(), JsonData::String(hash));
    data.insert(RESET_REQUIRED_FIELD.to_owned(), JsonData::Bool(true));
    data.insert(LAST_BREACH_CHECK_FIELD.to_owned(), JsonData::Null);
    Ok(())
}

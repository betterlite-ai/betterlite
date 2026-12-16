use betterlite_db::identity_rows::Payload;
use betterlite_server_base::key_fields::bulk::FailedKeyUpdate;
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::BulkError;
use crate::key_patch_fields::Row;
use crate::key_update_write::error::UpdateError;

pub fn failed(key: SecretString, error: &BulkError, info: Option<Row>) -> FailedKeyUpdate {
    // Neither exception text nor credential identifiers belong in persisted diagnostics.
    tracing::error!("a bulk key update failed");
    let message = reason(error);
    let raw = key.expose_secret();
    let hash = hash_token_if_needed(raw);
    let without_raw = if raw.is_empty() {
        message
    } else {
        message.replace(raw, "[redacted]")
    };
    let failed_reason = if hash.is_empty() {
        without_raw
    } else {
        without_raw.replace(&hash, "[redacted]")
    };
    let key_info = info.map(|mut fields| {
        fields.remove("token");
        Payload(fields)
    });
    FailedKeyUpdate {
        key,
        key_info,
        failed_reason,
    }
}

fn reason(error: &BulkError) -> String {
    if let BulkError::Update(source) = error {
        if let UpdateError::Http { detail, .. } = source.as_ref() {
            return detail.text().to_owned();
        }
        if let UpdateError::Validation(failure) = source.as_ref() {
            return failure.message();
        }
    }
    error.to_string()
}

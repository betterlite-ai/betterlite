use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::user_info::error::UserInfoError;

pub const SCIM_DIRECTORY_METADATA_KEYS: [&str; 3] =
    ["scim_enterprise", "scim_entitlements", "scim_roles"];

// _redact_scim_enterprise_metadata: untouched unless one of the directory-only keys is present
#[must_use]
pub fn redact_scim_metadata(metadata: Option<&Payload>) -> Option<Payload> {
    let payload = metadata?;
    let carries_directory_key = SCIM_DIRECTORY_METADATA_KEYS
        .iter()
        .any(|key| payload.0.contains_key(*key));
    if !carries_directory_key {
        return Some(payload.clone());
    }
    let kept = payload
        .0
        .iter()
        .filter(|(key, _)| !SCIM_DIRECTORY_METADATA_KEYS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Some(Payload(kept))
}

pub fn json_of<Out, T>(value: &T) -> Result<Out, UserInfoError>
where
    Out: DeserializeOwned,
    T: Serialize + ?Sized,
{
    let plain =
        serde_json::to_value(value).map_err(|error| UserInfoError::Build(error.to_string()))?;
    serde_json::from_value(plain).map_err(|error| UserInfoError::Build(error.to_string()))
}

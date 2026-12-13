pub mod options;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

use betterlite_auth::identity_grants::loaders::TeamLoader;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;
use thiserror::Error;

use crate::api::managed_store_access::assertion::assert_can_access_store_id;
use crate::api::managed_store_access::error::ManagedStoreAccessError;
use crate::api::managed_store_access::lookup::{ManagedStoreLookup, ManagedStoreRegistry};
use crate::api::vector_store_access::VectorStoreAccess;
use crate::api::vector_store_access::auth::ObjectPermissionLookup;
use crate::api::vector_store_access::store::ManagedVectorStore;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ScanError {
    #[error("Max depth of {limit} exceeded while scanning vector_store_id values")]
    Depth { limit: i64 },
    #[error("vector_store_id must be a non-empty string")]
    InvalidId,
}

impl ScanError {
    pub const STATUS: u16 = 400;
}

#[derive(Debug, Error)]
pub enum AuthorizationError<RegistryError: Error + 'static> {
    #[error(transparent)]
    Scan(#[from] ScanError),
    #[error(transparent)]
    Access(#[from] ManagedStoreAccessError<RegistryError>),
}

impl<RegistryError: Error + 'static> AuthorizationError<RegistryError> {
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::Scan(_) => ScanError::STATUS,
            Self::Access(source) => source.status(),
        }
    }

    #[must_use]
    pub fn detail(&self) -> JsonValue {
        match self {
            Self::Scan(error) => JsonValue::Object(Object::from_iter([(
                "error".to_owned(),
                JsonValue::String(error.to_string()),
            )])),
            Self::Access(source) => JsonValue::String(source.detail()),
        }
    }
}

#[derive(Debug)]
pub struct AuthorizedStores(BTreeMap<String, ManagedVectorStore>);

impl AsRef<BTreeMap<String, ManagedVectorStore>> for AuthorizedStores {
    fn as_ref(&self) -> &BTreeMap<String, ManagedVectorStore> {
        &self.0
    }
}

pub async fn authorize_nested<Registry, Permissions, Teams, Sessions>(
    payload: &JsonValue,
    max_depth: i64,
    lookup: &ManagedStoreLookup<'_, Registry>,
    access: &VectorStoreAccess<'_, Permissions, Teams, Sessions>,
    auth: &UserAPIKeyAuth,
) -> Result<AuthorizedStores, AuthorizationError<Registry::Error>>
where
    Registry: ManagedStoreRegistry,
    Permissions: ObjectPermissionLookup + ?Sized,
    Teams: TeamLoader + ?Sized,
    Sessions: UiSessionTeams + ?Sized,
{
    let mut stores = BTreeMap::new();
    for id in collect_vector_store_ids(payload, max_depth)? {
        let store = assert_can_access_store_id(lookup, access, id, auth, None).await?;
        if let Some(record) = store {
            stores.insert(id.to_owned(), record);
        }
    }
    Ok(AuthorizedStores(stores))
}

pub fn collect_vector_store_ids(
    payload: &JsonValue,
    max_depth: i64,
) -> Result<BTreeSet<&str>, ScanError> {
    if max_depth < 0 {
        return Err(ScanError::Depth { limit: max_depth });
    }
    let mut ids = BTreeSet::new();
    let mut stack = vec![(payload, 0_i64)];
    while let Some((current, depth)) = stack.pop() {
        let next = depth.saturating_add(1);
        if let Some(items) = current.as_array() {
            for item in items {
                schedule(&mut stack, item, next, max_depth)?;
            }
            continue;
        }
        let Some(fields) = current.as_object() else {
            continue;
        };
        for (key, value) in fields {
            if key == "vector_store_id" {
                let id = value
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .ok_or(ScanError::InvalidId)?;
                ids.insert(id);
            } else {
                schedule(&mut stack, value, next, max_depth)?;
            }
        }
    }
    Ok(ids)
}

fn schedule<'payload>(
    stack: &mut Vec<(&'payload JsonValue, i64)>,
    child: &'payload JsonValue,
    depth: i64,
    limit: i64,
) -> Result<(), ScanError> {
    if !child.is_object() && !child.is_array() {
        return Ok(());
    }
    if depth <= limit {
        stack.push((child, depth));
        return Ok(());
    }
    // A flat array beyond the limit cannot hide a store id.
    if child.as_array().is_some_and(|items| {
        items
            .iter()
            .all(|item| !item.is_array() && !item.is_object())
    }) {
        return Ok(());
    }
    Err(ScanError::Depth { limit })
}

use std::collections::BTreeSet;

use betterlite_auth::user_roles::UserRole;

use crate::tag_reads::error::TagReadError;
use crate::tag_reads::ports::TagReadStore;

// The caller fields _get_tag_list_scope and get_tag_daily_activity_api_key_filter read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TagReadCaller {
    pub user_id: Option<String>,
    pub current_api_key_hash: Option<String>,
    pub user_role: Option<UserRole>,
    pub admin_view: bool,
}

// The api_key_filter union: a requested scalar key, or the internal user's sorted key list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagApiKeyFilter {
    Requested(Option<String>),
    Keys(Vec<String>),
}

// user_api_key_has_admin_view or a role that is not an internal user reads every row.
fn is_scoped_caller(caller: &TagReadCaller) -> bool {
    !caller.admin_view
        && caller
            .user_role
            .is_some_and(UserRole::is_internal_user_role)
}

// _get_internal_user_api_keys: the current hashed key plus every token the user owns, sorted and deduplicated.
pub async fn internal_user_api_keys(
    store: &dyn TagReadStore,
    caller: &TagReadCaller,
) -> Result<Vec<String>, TagReadError> {
    if !is_scoped_caller(caller) {
        return Ok(Vec::new());
    }
    let mut keys = BTreeSet::new();
    if let Some(current) = caller
        .current_api_key_hash
        .as_deref()
        .filter(|key| !key.is_empty())
    {
        keys.insert(current.to_owned());
    }
    let Some(user_id) = caller.user_id.as_deref() else {
        return Ok(keys.into_iter().collect());
    };
    for token in store.user_tokens(user_id).await? {
        if !token.is_empty() {
            keys.insert(token);
        }
    }
    Ok(keys.into_iter().collect())
}

// _get_tag_list_scope: None reads every row, Some(keys) confines the group_by and the stored lookup together.
pub async fn tag_list_scope(
    store: &dyn TagReadStore,
    caller: &TagReadCaller,
) -> Result<Option<Vec<String>>, TagReadError> {
    if !is_scoped_caller(caller) {
        return Ok(None);
    }
    Ok(Some(internal_user_api_keys(store, caller).await?))
}

// get_tag_daily_activity_api_key_filter: the requested key must be one the internal user owns.
pub async fn daily_api_key_filter(
    store: &dyn TagReadStore,
    caller: &TagReadCaller,
    requested: Option<&str>,
) -> Result<TagApiKeyFilter, TagReadError> {
    if !is_scoped_caller(caller) {
        return Ok(TagApiKeyFilter::Requested(requested.map(str::to_owned)));
    }
    let keys = internal_user_api_keys(store, caller).await?;
    match requested {
        Some(key) if keys.iter().any(|owned| owned == key) => {
            Ok(TagApiKeyFilter::Requested(Some(key.to_owned())))
        }
        Some(_) => Ok(TagApiKeyFilter::Keys(Vec::new())),
        None => Ok(TagApiKeyFilter::Keys(keys)),
    }
}

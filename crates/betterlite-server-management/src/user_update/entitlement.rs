use betterlite_auth::auth_cache::keys::CacheKey;

// _invalidate_cached_user_entitlement's key list: the outgoing and incoming permission ids deduplicated,
// then the user-to-permission link and the bare user row when a user id is known.
#[must_use]
pub fn entitlement_cache_keys(
    existing_id: Option<&str>,
    incoming_id: Option<&str>,
    user_id: Option<&str>,
) -> Vec<String> {
    let mut ids: Vec<&str> = Vec::new();
    for id in [existing_id, incoming_id].into_iter().flatten() {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let mut keys: Vec<String> = ids
        .iter()
        .map(|id| CacheKey::ObjectPermissionId(id).render())
        .collect();
    if let Some(user_id) = user_id {
        keys.push(CacheKey::UserObjectPermissionId(user_id).render());
        keys.push(user_id.to_owned());
    }
    keys
}

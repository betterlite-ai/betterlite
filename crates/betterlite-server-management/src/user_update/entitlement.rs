use betterlite_auth::auth_cache::keys::CacheKey;

// _invalidate_cached_user_entitlement: the permission ids, then the user link and the bare user id.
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
    if let Some(link_user_id) = user_id {
        keys.push(CacheKey::UserObjectPermissionId(link_user_id).render());
        keys.push(link_user_id.to_owned());
    }
    keys
}

use super::caller::Caller;
use super::{GrantSource, ServerUnion, ToolsetCache, UnionReads};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use indexmap::IndexSet;
mod tests;

impl<U: UnionReads, G: GrantSource, C: ToolsetCache> ServerUnion<'_, U, G, C> {
    #[must_use]
    pub fn session_scope(auth: Option<&UserAPIKeyAuth>) -> Option<&str> {
        let key = auth?;
        if !key_identity(key).mcp_admitted_user_subject {
            return None;
        }
        source_identity(key).mcp_session_resource_server_id
    }

    pub async fn open_server_ids(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        allow_all: Option<&[String]>,
        submitted: Option<&[String]>,
    ) -> Vec<String> {
        if auth.is_some_and(|key| {
            let identity = source_identity(key);
            identity.mcp_toolset_id.is_some() || identity.mcp_explicit_grants_only
        }) {
            return Vec::new();
        }
        let Some(caller) = Caller::read(auth) else {
            return Vec::new();
        };
        let mut ids = allow_all.map_or_else(
            || self.registry.get_allow_all_keys_server_ids(),
            <[String]>::to_vec,
        );
        if caller.explicit_servers(auth).is_none() {
            let owned = match submitted {
                Some(given) => given.to_vec(),
                None => self.submitted_for(auth).await,
            };
            ids.extend(owned);
        }
        self.ordered(ids)
    }

    pub(super) fn ordered(&self, ids: Vec<String>) -> Vec<String> {
        let mut remaining: IndexSet<String> = ids.into_iter().collect();
        let mut ordered: Vec<String> = self
            .registry
            .get_registry()
            .into_iter()
            .map(|server| &server.fields.server_id)
            .filter(|id| remaining.shift_remove(*id))
            .cloned()
            .collect();
        ordered.extend(remaining);
        ordered
    }
}

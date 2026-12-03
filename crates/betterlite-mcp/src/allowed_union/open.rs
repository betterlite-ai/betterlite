use super::caller::Caller;
use super::submitted::SubmittedServers as _;
use super::{GrantSource, ServerUnion, ToolsetCache, UnionReads};
use crate::registry::servers::ServerRegistry;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use indexmap::IndexSet;
use std::future::Future;
mod tests;

// LiteLLM's operator_open_server_ids and _admitted_session_resource_scope, on a trait because the workspace denies multiple_inherent_impl
pub trait OpenChannels {
    #[must_use]
    fn session_scope<'key>(&self, auth: Option<&'key UserAPIKeyAuth>) -> Option<&'key str>;

    fn open_server_ids(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        allow_all: Option<&[String]>,
        submitted: Option<&[String]>,
    ) -> impl Future<Output = Vec<String>> + Send;
}
impl<U: UnionReads, G: GrantSource, C: ToolsetCache> OpenChannels for ServerUnion<'_, U, G, C> {
    fn session_scope<'key>(&self, auth: Option<&'key UserAPIKeyAuth>) -> Option<&'key str> {
        let key = auth?;
        if !key_identity(key).mcp_admitted_user_subject {
            return None;
        }
        source_identity(key).mcp_session_resource_server_id
    }

    async fn open_server_ids(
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
        ordered(self.registry, ids)
    }
}

pub(super) fn ordered(registry: &ServerRegistry, ids: Vec<String>) -> Vec<String> {
    let mut remaining: IndexSet<String> = ids.into_iter().collect();
    let mut ordered: Vec<String> = registry
        .get_registry()
        .into_iter()
        .map(|server| &server.fields.server_id)
        .filter(|id| remaining.shift_remove(*id))
        .cloned()
        .collect();
    ordered.extend(remaining);
    ordered
}

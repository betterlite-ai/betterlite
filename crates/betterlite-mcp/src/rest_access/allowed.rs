use super::error::{RestAccessError, RestDetail};
use crate::registry::lookup::ServerLookups as _;
use crate::registry::servers::ServerRegistry;
use crate::registry_ip_filter::filter_server_ids_by_ip;
use crate::server_record::MCPServer;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use std::collections::BTreeSet;
use std::future::Future;
mod tests;

pub trait AccessContexts: Send + Sync {
    fn contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, String>> + Send;
    fn allowed_servers(
        &self,
        context: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, String>> + Send;
}

#[derive(Debug)]
pub struct AllowedForCall {
    pub servers: Vec<MCPServer>,
    pub canonical_server_id: String,
}

#[must_use]
pub fn resolve_server_id_for_rest(
    registry: &ServerRegistry,
    requested: &str,
    allowed: &BTreeSet<String>,
    client_ip: Option<&str>,
) -> String {
    if allowed.contains(requested) {
        return requested.to_owned();
    }
    registry
        .server_by_name(requested, client_ip)
        .filter(|server| allowed.contains(&server.fields.server_id))
        .map_or_else(
            || requested.to_owned(),
            |server| server.fields.server_id.clone(),
        )
}

// ast-grep-ignore: no-long-names - B4727 and B4728 share this task's named entry point
pub async fn resolve_allowed_servers_with_ip_filter<P: AccessContexts>(
    registry: &ServerRegistry,
    port: &P,
    auth: &UserAPIKeyAuth,
    requested: &str,
    client_ip: Option<&str>,
) -> Result<AllowedForCall, RestAccessError> {
    let contexts = port.contexts(auth).await.map_err(RestAccessError::Port)?;
    let mut union = BTreeSet::new();
    for context in contexts {
        union.extend(
            port.allowed_servers(&context)
                .await
                .map_err(RestAccessError::Port)?,
        );
    }
    let ids: Vec<String> = union.into_iter().collect();
    let allowed: BTreeSet<String> = filter_server_ids_by_ip(registry, &ids, client_ip)
        .into_iter()
        .collect();
    let canonical_server_id = resolve_server_id_for_rest(registry, requested, &allowed, client_ip);
    if !allowed.contains(&canonical_server_id) {
        return Err(refusal(registry, requested, client_ip));
    }
    let servers = registry
        .get_registry()
        .into_iter()
        .filter(|server| allowed.contains(&server.fields.server_id))
        .cloned()
        .collect();
    Ok(AllowedForCall {
        servers,
        canonical_server_id,
    })
}

fn refusal(registry: &ServerRegistry, requested: &str, client_ip: Option<&str>) -> RestAccessError {
    let server = registry
        .server_by_id(requested, None)
        .or_else(|| registry.server_by_name(requested, None));
    let (status, error, message) = match (server, client_ip) {
        (Some(record), Some(ip)) if !registry.is_accessible_from_ip(record, Some(ip)) => (
            403,
            "ip_filtering",
            format!(
                "MCP server '{requested}' is not accessible from your IP address ({ip}). This server is restricted to internal networks only. To make it externally accessible, set 'available_on_public_internet: true' in the server configuration."
            ),
        ),
        (None, _) => (
            404,
            "server_not_found",
            format!("MCP server '{requested}' was not found"),
        ),
        (Some(_), _) => (
            403,
            "access_denied",
            format!("The key is not allowed to access server {requested}"),
        ),
    };
    RestAccessError::Http {
        status,
        detail: RestDetail::ErrorMessage {
            error: error.to_owned(),
            message,
        },
    }
}

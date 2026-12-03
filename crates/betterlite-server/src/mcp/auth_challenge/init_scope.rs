mod tests;

use futures_util::future::join_all;

use super::{ChallengePorts, RequestScope};
use crate::mcp::transport_checks::McpHttpError;

#[derive(Clone, Copy)]
pub struct InitializeOptions {
    pub scoped_server_endpoint: bool,
    pub is_initialize: bool,
}

pub async fn initialize_overrides<P: ChallengePorts>(
    ports: &P,
    scope: &RequestScope<'_>,
    options: InitializeOptions,
) -> Result<(Option<String>, Option<String>), McpHttpError> {
    let allowed = ports.allowed_servers(scope).await?;
    if options.is_initialize {
        ports.refuse_empty_initialize(&allowed, scope).await?;
    }
    // Wait for every cache attempt, including failures, before merging the shared cache.
    drop(
        join_all(
            allowed
                .iter()
                .map(|server| ports.cache_instructions(server)),
        )
        .await,
    );
    let instructions = ports.merge_instructions(&allowed).await?;
    let server_name = match allowed.as_slice() {
        [server] if options.scoped_server_endpoint => Some(
            server
                .fields
                .alias
                .as_deref()
                .filter(|name| !name.is_empty())
                .or(server
                    .fields
                    .server_name
                    .as_deref()
                    .filter(|name| !name.is_empty()))
                .or(Some(server.fields.name.as_str()).filter(|name| !name.is_empty()))
                .unwrap_or(&server.fields.server_id)
                .to_owned(),
        ),
        [] | [_] | [_, _, ..] => None,
    };
    Ok((instructions, server_name))
}

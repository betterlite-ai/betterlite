mod tests;

use futures_util::future::{BoxFuture, FutureExt as _, join_all};

use super::{ChallengePorts, RequestScope};
use crate::mcp::transport_checks::McpHttpError;

#[derive(Clone, Copy)]
pub struct InitializeOptions {
    pub scoped_server_endpoint: bool,
    pub is_initialize: bool,
}

type Overrides = (Option<String>, Option<String>);

pub fn initialize_overrides<'a, P>(
    ports: &'a P,
    scope: &'a RequestScope<'a>,
    options: InitializeOptions,
) -> BoxFuture<'a, Result<Overrides, McpHttpError>>
where
    P: ChallengePorts,
{
    Box::pin(async move {
        let allowed = ports.allowed_servers(scope).await?;
        if options.is_initialize {
            ports
                .refuse_empty_initialize(&allowed, scope)
                .boxed()
                .await?;
        }
        // Wait for every cache attempt, including failures, before merging the shared cache.
        let warming = allowed
            .iter()
            .map(|server| ports.cache_instructions(server).boxed());
        drop(join_all(warming).await);
        let instructions = ports.merge_instructions(&allowed).await?;
        let server_name = match allowed.as_slice() {
            [server] if options.scoped_server_endpoint => Some(
                [
                    server.fields.alias.as_deref(),
                    server.fields.server_name.as_deref(),
                    Some(server.fields.name.as_str()),
                ]
                .into_iter()
                .flatten()
                .find(|name| !name.is_empty())
                .unwrap_or(&server.fields.server_id)
                .to_owned(),
            ),
            [] | [_] | [_, _, ..] => None,
        };
        Ok((instructions, server_name))
    })
}

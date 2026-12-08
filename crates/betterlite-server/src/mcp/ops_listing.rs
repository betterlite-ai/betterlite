pub mod backend;
pub mod credentials;
pub mod error;
mod guard;
pub mod logging;
pub mod merge;
pub mod scope;
mod tests;

use self::backend::{Backend, DiscoveryItems, DiscoveryKind, ServerCall};
use self::credentials::Credentials;
use self::error::OperationsError;
use self::guard::guarded;
use self::logging::ListingLog;
use self::merge::{aggregate_server_key, filter_permissions, merge_tools};
use self::scope::Scope;
use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::debug::auth_diagnostics::request_context;
use crate::mcp::ops_auth::{HeaderInput, prepare_headers};
use crate::mcp::ops_scoping::denial::Denial;
use crate::mcp::ops_scoping::tools::{apply_display_names, filter_tools};
use crate::mcp::tool_search::identity::with_mcp_proxy_identity;
use betterlite_mcp::faults::list_outcomes::{AggregateToolListing, ServerOutcome};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use futures_util::{FutureExt as _, future::join_all};
use std::panic::AssertUnwindSafe;
use std::time::Duration;
use tokio::time::timeout;

pub struct Request<'call> {
    pub headers: HeaderInput<'call>,
    pub names: Option<&'call [String]>,
    pub client_ip: Option<&'call str>,
    pub root_path: &'call str,
    pub proxy_mode: bool,
}

pub struct Operations<Source, Tokens, Access, Log> {
    pub source: Source,
    pub credentials: Tokens,
    pub access: Access,
    pub log: Log,
    pub prefixes: PrefixPolicy,
    pub timeout: Duration,
}

struct Collected {
    listing: AggregateToolListing<MCPTool>,
    server_count: usize,
}

impl<Source: Backend, Tokens: Credentials, Access: Scope, Log: ListingLog>
    Operations<Source, Tokens, Access, Log>
{
    pub async fn tools(
        &self,
        request: &Request<'_>,
    ) -> Result<AggregateToolListing<MCPTool>, OperationsError<Access::Error>> {
        match self.get_tools(request).await {
            Ok(listing) => Ok(listing),
            Err(error @ OperationsError::Scope(Denial::Forbidden { .. })) => Err(error),
            Err(error) => {
                tracing::warn!(%error, "MCP listing failed");
                Ok(AggregateToolListing {
                    tools: Vec::new(),
                    outcomes: Vec::new(),
                })
            }
        }
    }

    pub async fn get_tools(
        &self,
        request: &Request<'_>,
    ) -> Result<AggregateToolListing<MCPTool>, OperationsError<Access::Error>> {
        let logging = self.log.begin(request).await;
        let collected = self.collect_tools(request).await;
        let server_count = collected.as_ref().map_or(0, |entry| entry.server_count);
        let result = collected.map(|entry| entry.listing);
        self.log
            .finish(logging, request, &result, server_count)
            .await;
        result
    }

    async fn collect_tools(
        &self,
        request: &Request<'_>,
    ) -> Result<Collected, OperationsError<Access::Error>> {
        let servers = self.access.servers(request).await?;
        let prefetched = self
            .credentials
            .prefetch(&servers, request.headers.auth)
            .await;
        let results = join_all(
            servers
                .iter()
                .map(|server| self.server_tools(server, &servers, request, &prefetched)),
        )
        .await;
        let collected = results.into_iter().collect::<Result<Vec<_>, _>>()?;
        Ok(Collected {
            server_count: servers.len(),
            listing: merge_tools(collected),
        })
    }

    async fn server_tools(
        &self,
        server: &MCPServer,
        scope: &[MCPServer],
        request: &Request<'_>,
        prefetched: &Tokens::Prefetched,
    ) -> Result<(String, Vec<MCPTool>, ServerOutcome), OperationsError<Access::Error>> {
        let input = HeaderInput {
            scope: Some(scope),
            per_server: request.headers.per_server,
            fallback: request.headers.fallback,
            oauth: request.headers.oauth,
            raw: request.headers.raw,
            auth: request.headers.auth,
            diagnostics: request.headers.diagnostics,
        };
        let mut context = request_context(request.headers.diagnostics);
        let mut headers = prepare_headers(server, &input, &mut context)?;
        self.credentials
            .resolve(server, request.headers.auth, prefetched, &mut headers)
            .await?;
        let pending = self.filtered_tools(
            ServerCall {
                server,
                request,
                headers,
            },
            &mut context,
        );
        let (tools, outcome) = guarded(pending, self.timeout).await;
        Ok((aggregate_server_key(server, &self.prefixes), tools, outcome))
    }

    async fn filtered_tools(
        &self,
        call: ServerCall<'_, '_>,
        context: &mut McpContext,
    ) -> Result<Vec<MCPTool>, OperationsError<Access::Error>> {
        let server = call.server;
        let request = call.request;
        let mut tools = self.source.tools(call, context).await?;
        filter_tools(&mut tools, server, &self.prefixes);
        let allowed = self
            .access
            .tools(server, request.headers.auth)
            .await
            .map_err(OperationsError::Service)?;
        filter_permissions(&mut tools, server, &self.prefixes, allowed.as_deref());
        if request.proxy_mode {
            tools = tools
                .iter()
                .map(|tool| with_mcp_proxy_identity(tool, &server.fields.server_id))
                .collect();
        } else {
            apply_display_names(&mut tools, server, &self.prefixes);
        }
        Ok(tools)
    }

    pub async fn discover(&self, kind: DiscoveryKind, request: &Request<'_>) -> DiscoveryItems {
        match self.get_discovery(kind, request).await {
            Ok(items) => items,
            Err(error) => {
                tracing::warn!(%error, "MCP discovery failed");
                DiscoveryItems::default()
            }
        }
    }

    async fn get_discovery(
        &self,
        kind: DiscoveryKind,
        request: &Request<'_>,
    ) -> Result<DiscoveryItems, OperationsError<Access::Error>> {
        let scope_servers: Vec<MCPServer> = self.access.servers(request).await?;
        let input = HeaderInput {
            scope: Some(&scope_servers),
            per_server: request.headers.per_server,
            fallback: request.headers.fallback,
            oauth: request.headers.oauth,
            raw: request.headers.raw,
            auth: request.headers.auth,
            diagnostics: request.headers.diagnostics,
        };
        let mut items = DiscoveryItems::default();
        for server in &scope_servers {
            let mut context = request_context(request.headers.diagnostics);
            let headers = prepare_headers(server, &input, &mut context)?;
            let pending = self.source.discover(
                kind,
                ServerCall {
                    server,
                    request,
                    headers,
                },
            );
            if let Ok(Ok(found)) =
                timeout(self.timeout, AssertUnwindSafe(pending).catch_unwind()).await
            {
                items.extend(found);
            } else {
                tracing::warn!("MCP discovery failed for one server");
            }
        }
        Ok(items)
    }

    pub async fn warm_up(
        &self,
        server: Option<&MCPServer>,
        tool_name: &str,
        allowed: &[MCPServer],
        request: &Request<'_>,
    ) {
        let Some(record) = server else {
            return;
        };
        if self.source.exposes(record, tool_name)
            || !allowed
                .iter()
                .any(|entry| entry.fields.server_id == record.fields.server_id)
        {
            return;
        }
        let names = [record.fields.server_id.clone()];
        let scoped = Request {
            names: Some(&names),
            headers: HeaderInput {
                scope: request.headers.scope,
                per_server: request.headers.per_server,
                fallback: request.headers.fallback,
                oauth: request.headers.oauth,
                raw: request.headers.raw,
                auth: request.headers.auth,
                diagnostics: request.headers.diagnostics,
            },
            client_ip: request.client_ip,
            root_path: request.root_path,
            proxy_mode: request.proxy_mode,
        };
        if let Err(error) = self.collect_tools(&scoped).await {
            tracing::debug!(%error, "MCP warm-up listing failed");
        }
    }
}

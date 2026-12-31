use std::{future::ready, sync::Arc, time::Duration};

use betterlite_auth::{key_context::view::token_view, resolved_key::auth::UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_mcp::outbound_credentials::adapter::challenge::raise_token_exchange_challenge;
use betterlite_mcp::registry::lookup::ServerLookups as _;
use betterlite_mcp::server_health::instructions::ServerInstructions as _;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::auth_challenge::{
    ChallengePorts, RequestScope,
    preemptive::PreemptiveInput,
    probe::{ProbeAnswer, probe_request},
};
use betterlite_server_mcp::mcp::ops_auth::initialize::{
    InitializeAccess, check_access, merge_instructions,
};
use betterlite_server_mcp::mcp::ops_gateway::backend::{GatewayBackend as _, ScopedCall};
use betterlite_server_mcp::mcp::ops_scoping::denial::Denial;
use betterlite_server_mcp::mcp::transport_checks::McpHttpError;
use betterlite_server_mcp::mcp::upstream_client::{Caller, ClientError};
use futures_util::FutureExt as _;
use http::header;
use secrecy::SecretString;
use url::Url;

use super::{Ports, ports::ProdPorts, scope::LiveScope};

pub(super) fn probe_post(
    url: &str,
    authorization: &SecretString,
    timeout: Duration,
) -> Option<OutboundRequest> {
    let target = Url::parse(url)
        .ok()
        .filter(|parsed| parsed.username().is_empty() && parsed.password().is_none())?;
    let (parts, body) = probe_request(url, authorization).ok()?.into_parts();
    Some(OutboundRequest {
        method: parts.method,
        url: target,
        query: Vec::new(),
        headers: parts.headers,
        body: RequestBody::Json(serde_json::to_vec(&body).ok()?),
        deadline: timeout,
    })
}

impl ChallengePorts for ProdPorts {
    async fn server_by_name(
        &self,
        name: &str,
        client_ip: Option<&str>,
    ) -> Result<Option<MCPServer>, McpHttpError> {
        let tools = self.tools()?;
        let servers = tools.mcp.core.registry.servers.read().await;
        Ok(servers.server_by_name(name, client_ip).cloned())
    }

    async fn ensure_discovered(&self, server: MCPServer) -> Result<MCPServer, McpHttpError> {
        let slots = Arc::clone(&self.tools()?.mcp.core.registry.slots);
        let discovered = slots.ensure_discovered(&server).boxed().await;
        discovered.map_err(|error| McpHttpError::from(ClientError::Discovery(error).response()))
    }

    async fn has_user_oauth_token(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<bool, McpHttpError> {
        let tools = self.tools()?;
        let caller = Caller {
            auth,
            raw_headers: &[],
            client_ip: None,
            root_path: &self.root,
        };
        tools
            .upstream
            .clients
            .has_user_oauth_token(server, &caller)
            .boxed()
            .await
            .map_err(|error| McpHttpError::from(error.response()))
    }

    async fn preflight_token_exchange(
        &self,
        server: &MCPServer,
        input: &PreemptiveInput<'_>,
    ) -> Result<(), McpHttpError> {
        let tools = self.tools()?;
        let raw: Vec<_> = input
            .raw_headers
            .into_iter()
            .flatten()
            .map(|(name, value)| {
                let text: String = value.as_bytes().iter().copied().map(char::from).collect();
                (name.as_str().to_owned(), SecretString::from(text))
            })
            .collect();
        let caller = Caller {
            auth: input.scope.auth,
            raw_headers: &raw,
            client_ip: input.scope.client_ip,
            root_path: input.view.effective_root_path,
        };
        tools
            .upstream
            .clients
            .preflight_token_exchange(server, input.oauth2_headers, &caller)
            .boxed()
            .await
            .map_err(|error| McpHttpError::from(error.response()))
    }

    fn token_exchange_challenge(
        &self,
        server: &MCPServer,
        root_path: &str,
    ) -> impl Future<Output = McpHttpError> + Send {
        ready(McpHttpError::from(raise_token_exchange_challenge(
            server, root_path, &self.root, None,
        )))
    }

    async fn allowed_servers(
        &self,
        scope: &RequestScope<'_>,
    ) -> Result<Vec<MCPServer>, McpHttpError> {
        let (tools, call) = scoped_backend(self, scope)?;
        tools.request_scope(call).await.map_err(|error| {
            tracing::error!(%error, "MCP scope resolution failed");
            McpHttpError {
                status: 500,
                detail: JsonValue::String("MCP scope unavailable".to_owned()),
                headers: Vec::new(),
            }
        })
    }

    async fn refuse_empty_initialize(
        &self,
        allowed: &[MCPServer],
        scope: &RequestScope<'_>,
    ) -> Result<(), McpHttpError> {
        let (tools, call) = scoped_backend(self, scope)?;
        let access = InitializeAccess {
            allowed,
            has_api_key: call
                .auth
                .is_some_and(|auth| token_view(auth).api_key_present),
            requested: call.names,
        };
        let live = LiveScope(&tools);
        let Err(denial) = check_access(&access, live.denial(&call)).boxed().await else {
            return Ok(());
        };
        let status = denial.status().as_u16();
        let detail = match denial {
            Denial::Forbidden { detail } => serde_json::to_value(detail).unwrap_or(JsonValue::Null),
            Denial::Probe(error) => JsonValue::String(error.to_string()),
        };
        Err(McpHttpError {
            status,
            detail,
            headers: Vec::new(),
        })
    }

    async fn cache_instructions(&self, server: &MCPServer) -> Result<(), McpHttpError> {
        // Box the lookup and probe together to keep the backend type out of join_all.
        async {
            let tools = self.tools()?;
            let health = &tools.mcp.core.health;
            health.ensure_instructions_cached(server).await;
            Ok(())
        }
        .boxed()
        .await
    }

    fn merge_instructions(
        &self,
        allowed: &[MCPServer],
    ) -> impl Future<Output = Result<Option<String>, McpHttpError>> + Send {
        let merged = self.tools().map(|tools| {
            let health = &tools.mcp.core.health;
            health.with_cached_instructions(|cached| merge_instructions(allowed, cached))
        });
        ready(merged)
    }

    async fn probe(
        &self,
        url: &str,
        authorization: &SecretString,
        timeout: Duration,
    ) -> ProbeAnswer {
        let fallback = ProbeAnswer {
            status: 200,
            www_authenticate: None,
        };
        let Some(post) = probe_post(url, authorization, timeout) else {
            return fallback;
        };
        let Ok(stream) = self.http.send(post).boxed().await else {
            return fallback;
        };
        let challenge = stream
            .response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        ProbeAnswer {
            status: stream.response.status().as_u16(),
            www_authenticate: challenge,
        }
    }
}

fn scoped_backend<'request>(
    ports: &ProdPorts,
    scope: &RequestScope<'request>,
) -> Result<(Arc<Ports>, ScopedCall<'request>), McpHttpError> {
    let tools = ports.tools()?;
    let call = ScopedCall {
        auth: scope.auth,
        names: scope.mcp_servers,
        client_ip: scope.client_ip,
    };
    Ok((tools, call))
}

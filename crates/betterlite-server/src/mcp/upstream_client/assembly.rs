use super::resolution::{LegacyState, Resolution, legacy_source, subject};
use super::session::{base_client, session_settings};
use super::stdio::stdio_config;
use super::{ClientRequest, Error, PreparedClient, UpstreamClients};
use crate::mcp::debug::auth_diagnostics::record_auth_resolution;
use crate::mcp::oauth_caches::auth::{McpAuthOverride, McpAuthValue};
use crate::mcp::oauth_caches::{resolve_mcp_auth, resolved_token_header};
use crate::mcp::upstream_auth::failures::spec_fail_closed;
use crate::mcp::upstream_auth::openapi::passthrough_token;
use crate::mcp::upstream_auth::take_forwarded_authorization;
use betterlite_db::mcp_stored_contracts::{MCPAuth, MCPTransport};
use betterlite_http::mcp_sigv4::{McpSigV4Auth, McpSigV4Settings};
use betterlite_mcp::credential_contracts::auth_spec::{AuthResolution, AuthSpecKind};
use betterlite_mcp::credential_contracts::server_spec::ServerSpec;
use betterlite_mcp::credentials::{AuthValue, McpClient};
use betterlite_mcp::outbound_credentials::adapter::prepare::prepare_mcp_client;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use secrecy::ExposeSecret as _;
use std::sync::Arc;

impl UpstreamClients {
    pub async fn create_client(
        &self,
        request: &mut ClientRequest<'_>,
        context: &mut McpContext,
    ) -> Result<PreparedClient, Error> {
        record_auth_resolution(
            context,
            &request.server.fields.server_id,
            AuthResolution::Unresolved,
        );
        let server = self.services.discovery.resolve(request.server).await?;
        let spec = credential_spec(self, &server, request)?;
        let mut auth = base_client(self, &server, request.extra_headers.clone())?;
        if let Some(value) = spec {
            resolve(self, (&server, &value), request, &mut auth, context).await?;
        } else {
            legacy(self, &server, request, &mut auth, context).await?;
        }
        let mut settings = session_settings(self, &server, request);
        if server.fields.transport == MCPTransport::Stdio {
            settings.stdio = stdio_config(
                &server,
                &self.settings.stdio,
                &mut request.stdio_env,
                &self.settings.npm_cache_dir,
            )?;
            record_auth_resolution(
                context,
                &request.server.fields.server_id,
                AuthResolution::NotApplicable,
            );
        } else {
            prepare_mcp_client(&server, &auth).map_err(|error| {
                self.credential_error(&server, AuthSpecKind::None, request.caller.root_path, error)
            })?;
        }
        Ok(PreparedClient { auth, settings })
    }
}

async fn resolve(
    clients: &UpstreamClients,
    target: (&MCPServer, &ServerSpec),
    request: &ClientRequest<'_>,
    auth: &mut McpClient,
    context: &mut McpContext,
) -> Result<(), Error> {
    let (server, spec) = target;
    let (token, mut headers) = if spec.config.kind() == AuthSpecKind::Passthrough {
        let (forwarded, rest) = take_forwarded_authorization(Some(&request.extra_headers));
        (
            passthrough_token(request.mcp_auth_header).or(forwarded),
            rest.unwrap_or_default(),
        )
    } else {
        (request.subject_token.clone(), request.extra_headers.clone())
    };
    let input = Resolution {
        server,
        spec,
        subject: subject(&request.caller, token.as_ref())?,
        root_path: request.caller.root_path,
    };
    auth.resolved_auth = clients
        .resolve_v2_auth(input, &mut headers, context)
        .await?;
    auth.credential_slot = auth
        .resolved_auth
        .as_ref()
        .and_then(|value| value.header_name().map(str::to_owned));
    auth.extra_headers = headers
        .into_iter()
        .map(|(name, value)| (name, value.expose_secret().to_owned()))
        .collect();
    Ok(())
}

async fn legacy(
    clients: &UpstreamClients,
    server: &MCPServer,
    request: &ClientRequest<'_>,
    auth: &mut McpClient,
    context: &mut McpContext,
) -> Result<(), Error> {
    let supplied = request.mcp_auth_header.map(|value| match value {
        AuthValue::Text(text) => McpAuthOverride::Text(text.clone()),
        AuthValue::Headers(headers) => McpAuthOverride::Headers(headers.clone()),
    });
    let value = resolve_mcp_auth(server, supplied.as_ref(), &clients.services.legacy).await?;
    auth.auth_header_name = resolved_token_header(server, supplied.as_ref()).map(str::to_owned);
    auth.credential_slot.clone_from(&auth.auth_header_name);
    if let Some(resolved) = value {
        auth.update_auth_value(match resolved {
            McpAuthValue::Text(text) => AuthValue::Text(text),
            McpAuthValue::Headers(headers) => AuthValue::Headers(headers),
        });
    }
    if server.fields.transport == MCPTransport::Stdio {
        return Ok(());
    }
    if server.fields.auth_type == Some(MCPAuth::AwsSigv4) {
        auth.aws_auth = Some(Arc::new(signer(clients, server).await?));
    }
    let source = legacy_source(
        LegacyState {
            aws: auth.aws_auth.is_some(),
            supplied: request.mcp_auth_header.is_some(),
            value: auth.auth_value.is_some(),
        },
        &request.extra_headers,
        auth.auth_header_name.as_deref(),
    );
    record_auth_resolution(context, &request.server.fields.server_id, source);
    Ok(())
}

async fn signer(clients: &UpstreamClients, server: &MCPServer) -> Result<McpSigV4Auth, Error> {
    let fields = &server.fields;
    let settings = McpSigV4Settings {
        aws_access_key_id: fields
            .aws_access_key_id
            .as_ref()
            .map(|value| value.0.0.clone()),
        aws_secret_access_key: fields
            .aws_secret_access_key
            .as_ref()
            .map(|value| value.0.0.clone()),
        aws_session_token: fields
            .aws_session_token
            .as_ref()
            .map(|value| value.0.0.clone()),
        aws_region_name: fields.aws_region_name.clone(),
        aws_service_name: fields.aws_service_name.clone(),
        aws_role_name: fields.aws_role_name.clone(),
        aws_session_name: fields.aws_session_name.clone(),
    };
    Ok(clients.services.aws.signer(settings).await?)
}

fn credential_spec(
    clients: &UpstreamClients,
    server: &MCPServer,
    request: &ClientRequest<'_>,
) -> Result<Option<ServerSpec>, Error> {
    let mut spec = if server.fields.transport == MCPTransport::Stdio {
        None
    } else {
        spec_fail_closed(server).map_err(|error| {
            clients.credential_error(server, AuthSpecKind::None, request.caller.root_path, error)
        })?
    };
    if request.mcp_auth_header.is_some()
        && spec.as_ref().is_some_and(|value| {
            !matches!(
                value.config.kind(),
                AuthSpecKind::AuthorizationCode
                    | AuthSpecKind::IdJag
                    | AuthSpecKind::Passthrough
                    | AuthSpecKind::TokenExchange
            )
        })
    {
        spec = None;
    }
    Ok(spec)
}

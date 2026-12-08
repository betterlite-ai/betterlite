use super::assembly::{credential_spec, legacy, resolve};
use super::environment::UserEnvironment;
use super::ports::UserEnvReader;
use super::resolution::{Resolution, choose_headers, subject};
use super::session::{base_client, session_settings};
use super::stdio::stdio_config;
use super::{
    Caller, ClientError, ClientRequest, PreparedClient, Services, Settings, UpstreamClients,
};
use crate::mcp::debug::auth_diagnostics::record_auth_resolution;
use crate::mcp::upstream_auth::Headers;
use crate::mcp::upstream_auth::failures::spec_fail_closed;
use crate::mcp::upstream_auth::tokens::{extract_bearer_token, extract_subject_token};
use betterlite_db::mcp_stored_contracts::{MCPAuth, MCPTransport};
use betterlite_guardrails::mcp_jwt_signer::JwtSigner;
use betterlite_mcp::credential_contracts::auth_spec::{AuthResolution, AuthSpecKind};
use betterlite_mcp::credential_contracts::errors::{CredError, Unauthorized};
use betterlite_mcp::credentials::ResolvedAuth;
use betterlite_mcp::discovery_slots::clock::Clock;
use betterlite_mcp::outbound_credentials::adapter::challenge::{
    raise_token_exchange_challenge, raise_user_oauth_challenge,
};
use betterlite_mcp::outbound_credentials::adapter::errors::raise_public;
use betterlite_mcp::outbound_credentials::adapter::prepare::prepare_mcp_client;
use betterlite_mcp::outbound_credentials::adapter::to_server_spec;
use betterlite_mcp::outbound_credentials::resolver::source::resolve_with_source;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_payload::rules::MCP_STDIO_DISABLED_MESSAGE;
use betterlite_mcp::server_record::MCPServer;
use indexmap::IndexMap;
use std::sync::{Arc, Mutex};

impl UpstreamClients {
    #[must_use]
    pub fn new(
        services: Services,
        settings: Settings,
        reader: Option<Arc<dyn UserEnvReader>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let environment = UserEnvironment {
            reader,
            clock,
            proxy_base_url: settings.proxy_base_url.clone(),
            cache: Mutex::new(IndexMap::new()),
        };
        Self {
            services,
            settings,
            environment,
        }
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8461 requires this live slot accessor for B8462.
    pub fn jwt_signer(&self) -> Option<Arc<JwtSigner>> {
        self.services.signer.get()
    }

    pub async fn create_client(
        &self,
        request: &mut ClientRequest<'_>,
        context: &mut McpContext,
    ) -> Result<PreparedClient, ClientError> {
        record_auth_resolution(
            context,
            &request.server.fields.server_id,
            AuthResolution::Unresolved,
        );
        let server = self.services.discovery.resolve(request.server).await?;
        let spec = credential_spec(self, &server, request)?;
        let mut auth = base_client(self, &server, request.extra_headers.clone())?;
        if let Some(value) = spec {
            auth = resolve(self, (&server, &value), request, auth, context).await?;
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

    pub async fn preflight_token_exchange(
        &self,
        server: &MCPServer,
        oauth2: Option<&Headers>,
        caller: &Caller<'_>,
    ) -> Result<(), ClientError> {
        let token = extract_subject_token(oauth2, caller.raw_headers, caller.auth)?;
        let applicable = (server.fields.auth_type == Some(MCPAuth::Oauth2TokenExchange)
            && extract_bearer_token(oauth2, &[]).is_some())
            || (server.fields.auth_type == Some(MCPAuth::Oauth2IdJag) && token.is_none());
        if !applicable {
            return Ok(());
        }
        let resolved = self.services.discovery.resolve(server).await?;
        let Some(spec) = spec_fail_closed(&resolved).map_err(|error| {
            self.credential_error(&resolved, AuthSpecKind::None, caller.root_path, error)
        })?
        else {
            return Ok(());
        };
        let kind = spec.config.kind();
        if !matches!(kind, AuthSpecKind::TokenExchange | AuthSpecKind::IdJag) {
            return Ok(());
        }
        if kind == AuthSpecKind::TokenExchange && token.is_none() {
            return Err(self.credential_error(
                &resolved,
                kind,
                caller.root_path,
                CredError::Unauthorized(Unauthorized {
                    detail: "Missing subject token".to_owned(),
                    www_authenticate: None,
                    body: None,
                    claims: None,
                }),
            ));
        }
        self.services
            .credentials
            .resolve_credentials(&subject(caller, token.as_ref())?, &spec)
            .await
            .map(|_auth| ())
            .map_err(|error| self.credential_error(&resolved, kind, caller.root_path, error))
    }

    pub async fn has_user_oauth_token(
        &self,
        server: &MCPServer,
        caller: &Caller<'_>,
    ) -> Result<bool, ClientError> {
        let Some(spec) = to_server_spec(server).map_err(|error| {
            self.credential_error(server, AuthSpecKind::None, caller.root_path, error)
        })?
        else {
            return Ok(false);
        };
        Ok(self
            .services
            .credentials
            .has_user_token(&subject(caller, None)?, &spec)
            .await)
    }

    pub async fn resolve_v2_auth(
        &self,
        input: Resolution<'_>,
        headers: &mut Headers,
        context: &mut McpContext,
    ) -> Result<Option<Arc<dyn ResolvedAuth>>, ClientError> {
        let credential =
            resolve_with_source(&self.services.credentials, &input.subject, input.spec)
                .await
                .map_err(|error| {
                    record_auth_resolution(
                        context,
                        &input.server.fields.server_id,
                        AuthResolution::Failed,
                    );
                    self.credential_error(
                        input.server,
                        input.spec.config.kind(),
                        input.root_path,
                        error,
                    )
                })?;
        let (keep, source) = choose_headers(
            input.spec.config.kind(),
            credential.auth.header_name(),
            credential.source,
            headers,
        );
        record_auth_resolution(context, &input.server.fields.server_id, source);
        Ok(keep.then_some(credential.auth))
    }

    pub(super) fn credential_error(
        &self,
        server: &MCPServer,
        kind: AuthSpecKind,
        root: &str,
        source: CredError,
    ) -> ClientError {
        let response = if let CredError::Unauthorized(details) = &source {
            match kind {
                AuthSpecKind::AuthorizationCode => {
                    raise_user_oauth_challenge(server, root, &self.settings.scalar_root_path)
                }
                AuthSpecKind::TokenExchange => raise_token_exchange_challenge(
                    server,
                    root,
                    &self.settings.scalar_root_path,
                    details.claims.as_deref(),
                ),
                AuthSpecKind::ClientCredentials
                | AuthSpecKind::IdJag
                | AuthSpecKind::ApiKey
                | AuthSpecKind::Passthrough
                | AuthSpecKind::None
                | AuthSpecKind::AwsSigv4 => raise_public(&source),
            }
        } else {
            raise_public(&source)
        };
        ClientError::Credential {
            response,
            source: Box::new(source),
        }
    }

    #[must_use]
    pub fn skip_blocked_stdio(&self, server: &MCPServer, listing: &str) -> bool {
        if server.fields.transport != MCPTransport::Stdio || self.settings.stdio.enabled {
            return false;
        }
        tracing::debug!(
            "Skipping {listing} listing for MCP server {}: {MCP_STDIO_DISABLED_MESSAGE}",
            server.fields.name
        );
        true
    }
}

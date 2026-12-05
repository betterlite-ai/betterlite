use super::resolution::subject;
use super::{Caller, Error, UpstreamClients};
use crate::mcp::upstream_auth::Headers;
use crate::mcp::upstream_auth::failures::spec_fail_closed;
use crate::mcp::upstream_auth::tokens::{extract_bearer_token, extract_subject_token};
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::credential_contracts::auth_spec::AuthSpecKind;
use betterlite_mcp::credential_contracts::errors::{CredError, Unauthorized};
use betterlite_mcp::outbound_credentials::adapter::to_server_spec;
use betterlite_mcp::server_record::MCPServer;

impl UpstreamClients {
    pub async fn preflight_token_exchange(
        &self,
        server: &MCPServer,
        oauth2: Option<&Headers>,
        caller: &Caller<'_>,
    ) -> Result<(), Error> {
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
    ) -> Result<bool, Error> {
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
}

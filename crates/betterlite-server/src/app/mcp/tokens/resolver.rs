mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::credential_contracts::auth_config::id_jag::ClientAuth;
use betterlite_mcp::credential_contracts::errors::CredResult;
use betterlite_mcp::outbound_credentials::collaborators::{
    BoxFuture, ClientCredentialsSource, CredentialRequest, ExchangeRequest,
    ExchangedToken as ResolverExchangedToken, OAuthToken as ResolverToken, TokenEndpointClient,
    TokenExchanger,
};
use betterlite_mcp::outbound_credentials::resolver::{Collaborators, UpstreamCredentialProvider};
use betterlite_server_mcp::mcp::outbound_credentials::SystemWallClock;
use betterlite_server_mcp::mcp::outbound_credentials::client_credentials::source::{
    ClientCredentialsTokenSource, Tunables,
};
use betterlite_server_mcp::mcp::outbound_credentials::client_credentials::token_post::HttpGrantPost;
use betterlite_server_mcp::mcp::outbound_credentials::token_endpoint::TokenEndpointClient as HttpTokenEndpoint;
use betterlite_server_mcp::mcp::outbound_credentials::token_endpoint::post::HttpTokenPost;
use betterlite_server_mcp::mcp::outbound_credentials::token_exchange_provider::{
    BuiltTokenExchanger, TokenExchangeTunables, build_token_exchanger,
};
use futures_util::TryFutureExt as _;
use secrecy::{ExposeSecret as _, SecretString};

use super::per_user::{PerUserStore, ResolverTokens};
use super::sso::SsoAssertions;
use crate::app::mcp::core::McpCore;
use crate::state::shared::Shared;

// the resolver's bearer, which an exchanged and a client-credentials token both become
type Minted<'call> = BoxFuture<'call, CredResult<ResolverToken>>;

// build_token_exchanger(), the token_exchanger LiteLLM's MCPServerManager hands its one resolver
pub struct ResolverExchanger {
    pub exchanger: BuiltTokenExchanger<ProxiedClient>,
}

impl TokenExchanger for ResolverExchanger {
    fn exchange<'call>(&'call self, request: ExchangeRequest<'call>) -> Minted<'call> {
        let subject_token = request.subject_token.expose_secret();
        let exchanged = self.exchanger.exchange(
            subject_token,
            request.server,
            request.config,
            request.tenant_id,
        );
        Box::pin(exchanged.map_ok(ResolverToken::from))
    }

    fn invalidate<'call>(&'call self, request: ExchangeRequest<'call>) -> BoxFuture<'call, ()> {
        let subject_token = request.subject_token.expose_secret();
        Box::pin(self.exchanger.invalidate(
            subject_token,
            request.server,
            request.config,
            request.tenant_id,
        ))
    }
}

// TokenEndpointClient(), the token_endpoint LiteLLM's resolver builds when none is passed
pub struct ResolverEndpoint {
    pub client: HttpTokenEndpoint<HttpTokenPost>,
}

impl TokenEndpointClient for ResolverEndpoint {
    fn fetch<'call>(
        &'call self,
        endpoint: &'call str,
        client_id: &'call str,
        grant_params: &'call BTreeMap<String, String>,
        client_auth: &'call ClientAuth,
    ) -> BoxFuture<'call, CredResult<ResolverExchangedToken>> {
        Box::pin(async move {
            let token = self
                .client
                .fetch(endpoint, client_id, grant_params, client_auth)
                .await?;
            Ok(ResolverExchangedToken {
                access_token: SecretString::from(token.access_token),
                expires_in: token.expires_in,
            })
        })
    }
}

// ClientCredentialsTokenSource(), the client_credentials_source LiteLLM's resolver builds when none is passed
pub struct ResolverClientCredentials {
    pub source: ClientCredentialsTokenSource,
}

impl ClientCredentialsSource for ResolverClientCredentials {
    fn get<'call>(&'call self, request: CredentialRequest<'call>) -> Minted<'call> {
        let granted = self.source.get(request.server_id, request.config);
        Box::pin(granted.map_ok(ResolverToken::from))
    }

    fn refetch<'call>(
        &'call self,
        request: CredentialRequest<'call>,
        failed_access_token: &'call SecretString,
    ) -> BoxFuture<'call, Option<SecretString>> {
        Box::pin(
            self.source
                .refetch(request.server_id, request.config, failed_access_token),
        )
    }
}

// MCPServerManager's cred_provider; both token endpoint posts use the cached client's timeout, as LiteLLM's do
#[must_use]
pub fn credential_resolver(
    core: &McpCore,
    shared: &Shared,
    per_user: &Arc<PerUserStore>,
    assertions: &Arc<SsoAssertions>,
) -> UpstreamCredentialProvider {
    let http = Arc::new(shared.http.clone());
    let deadline = core.settings.client_timeout;
    let collaborators = Collaborators::default()
        .with_oauth_token_store(Arc::new(ResolverTokens {
            store: Arc::clone(per_user),
        }))
        .with_token_exchanger(Arc::new(ResolverExchanger {
            exchanger: build_token_exchanger(shared.http.clone(), TokenExchangeTunables::default()),
        }))
        .with_token_endpoint(Arc::new(ResolverEndpoint {
            client: HttpTokenEndpoint::new(HttpTokenPost {
                client: Arc::clone(&http),
                deadline,
            }),
        }))
        .with_client_credentials_source(Arc::new(ResolverClientCredentials {
            source: ClientCredentialsTokenSource::new(
                Arc::new(HttpGrantPost {
                    client: http,
                    deadline,
                }),
                None,
                Arc::new(SystemWallClock),
                Tunables::default(),
            ),
        }))
        .with_sso_assertion_store(Arc::<SsoAssertions>::clone(assertions));
    UpstreamCredentialProvider { collaborators }
}

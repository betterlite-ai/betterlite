mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::credential_contracts::{auth_config::id_jag::ClientAuth, errors::CredResult};
use betterlite_mcp::outbound_credentials::{
    collaborators::{
        BoxFuture, ClientCredentialsSource, CredentialRequest, ExchangeRequest, ExchangedToken,
        OAuthToken, TokenEndpointClient, TokenExchanger,
    },
    resolver::{Collaborators, UpstreamCredentialProvider},
};
use betterlite_server_mcp::mcp::outbound_credentials::{
    OAuthToken as StoredToken, SystemWallClock,
    client_credentials::{
        source::{ClientCredentialsTokenSource, Tunables},
        token_post::HttpGrantPost,
    },
    token_endpoint::{TokenEndpointClient as EndpointClient, post::HttpTokenPost},
    token_exchange_provider::{BuiltTokenExchanger, TokenExchangeTunables, build_token_exchanger},
};
use secrecy::{ExposeSecret as _, SecretString};

use super::per_user::UserStore;
use super::sso::Assertions;

// Keep refresh tokens and identity proofs inside the store.
pub(super) fn bearer(token: StoredToken) -> OAuthToken {
    let access_token = SecretString::from(token.access_token);
    OAuthToken {
        access_token,
        expires_at: token.expires_at,
        scopes: token.scopes,
    }
}

type Grant<'call> = BoxFuture<'call, CredResult<OAuthToken>>;
type ExchangeLeg<'call> = BoxFuture<'call, CredResult<ExchangedToken>>;

struct Exchange(BuiltTokenExchanger<ProxiedClient>);

impl TokenExchanger for Exchange {
    fn exchange<'call>(&'call self, request: ExchangeRequest<'call>) -> Grant<'call> {
        Box::pin(async move {
            self.0
                .exchange(
                    request.subject_token.expose_secret(),
                    request.server,
                    request.config,
                    request.tenant_id,
                )
                .await
                .map(bearer)
        })
    }

    fn invalidate<'call>(&'call self, request: ExchangeRequest<'call>) -> BoxFuture<'call, ()> {
        Box::pin(self.0.invalidate(
            request.subject_token.expose_secret(),
            request.server,
            request.config,
            request.tenant_id,
        ))
    }
}

struct Clients(ClientCredentialsTokenSource);

impl ClientCredentialsSource for Clients {
    fn get<'call>(&'call self, request: CredentialRequest<'call>) -> Grant<'call> {
        Box::pin(async move {
            self.0
                .get(request.server_id, request.config)
                .await
                .map(bearer)
        })
    }

    fn refetch<'call>(
        &'call self,
        request: CredentialRequest<'call>,
        failed_access_token: &'call SecretString,
    ) -> BoxFuture<'call, Option<SecretString>> {
        Box::pin(
            self.0
                .refetch(request.server_id, request.config, failed_access_token),
        )
    }
}

struct Endpoint(EndpointClient<HttpTokenPost>);

impl TokenEndpointClient for Endpoint {
    fn fetch<'call>(
        &'call self,
        endpoint: &'call str,
        client_id: &'call str,
        grant_params: &'call BTreeMap<String, String>,
        client_auth: &'call ClientAuth,
    ) -> ExchangeLeg<'call> {
        Box::pin(async move {
            let token = self
                .0
                .fetch(endpoint, client_id, grant_params, client_auth)
                .await?;
            Ok(ExchangedToken {
                access_token: SecretString::from(token.access_token),
                expires_in: token.expires_in,
            })
        })
    }
}

pub(super) fn build(
    http: &ProxiedClient,
    oauth: &Arc<UserStore>,
    assertions: &Arc<Assertions>,
) -> Arc<UpstreamCredentialProvider> {
    let client = Arc::new(http.clone());
    let deadline = http.limits.read_timeout;
    let endpoint = EndpointClient::new(HttpTokenPost {
        client: Arc::clone(&client),
        deadline,
    });
    let exchange = build_token_exchanger(http.clone(), TokenExchangeTunables::default());
    let clients = ClientCredentialsTokenSource::new(
        Arc::new(HttpGrantPost { client, deadline }),
        None,
        Arc::new(SystemWallClock),
        Tunables::default(),
    );
    let collaborators = Collaborators::default()
        .with_oauth_token_store(Arc::<UserStore>::clone(oauth))
        .with_sso_assertion_store(Arc::<Assertions>::clone(assertions))
        .with_token_endpoint(Arc::new(Endpoint(endpoint)))
        .with_token_exchanger(Arc::new(Exchange(exchange)))
        .with_client_credentials_source(Arc::new(Clients(clients)));
    Arc::new(UpstreamCredentialProvider { collaborators })
}

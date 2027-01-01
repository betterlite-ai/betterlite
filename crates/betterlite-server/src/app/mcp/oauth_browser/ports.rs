mod tests;

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::{
    database_replica::stores::RoutedStores,
    mcp::table_access::store::McpTableStore,
    mcp_user_credentials::{store::get_user_oauth_credential, types::OAuthCredentialPayload},
};
use betterlite_mcp::{
    gateway_dcr::ports::{
        ConsentTeam, LookupConsentTeams, LookupServerReachability, ReloadUserFailure,
    },
    gateway_dcr::single_use::{ClaimAuthority, ClaimBackend, ClaimBackendError},
    oauth_resource::base_url::RequestOrigin,
    redirect_trust::{RedirectAllowlists, trusted::validate_trusted_redirect_uri},
    registry::servers::SharedRegistry,
    server_record::MCPServer,
};
use betterlite_server_mcp::mcp::{
    auth_flows::{RequestBase as _, UserAccess as _},
    dcr_flows::shared::redirect_rejection,
    oauth_browser::ports::{
        CredentialRead, ReadFailure, RedirectTrust, SessionReader, TrustRejection,
    },
    oauth_routes::ports::{FlowError, RequestParts, SessionLookup},
};
use tokio::sync::OnceCell;

use crate::app::mcp::oauth_flows::{
    gateway::RedisClaims, request::Base, shared_flows::Flows, users::Users,
};
use crate::app::mcp::tokens::sessions::Sessions;

impl SessionReader for Flows {
    fn session_user_id(&self, parts: &RequestParts) -> impl Future<Output = Option<String>> + Send {
        self.0.auth.users.session_user_id(parts)
    }
}

// The replay record must outlive the request's registry snapshot, including without Redis.
#[derive(Clone)]
pub(super) struct Claims(pub(super) Arc<ClaimAuthority<RedisClaims>>);

impl ClaimBackend for Claims {
    async fn increment(&self, key: &str, ttl_seconds: i64) -> Result<u64, ClaimBackendError> {
        match self.0.as_ref() {
            ClaimAuthority::Local(store) => Ok(store.increment(key, ttl_seconds)),
            ClaimAuthority::Shared(redis) => redis.increment(key, ttl_seconds).await,
        }
    }

    async fn read(&self, key: &str) -> Result<Option<u64>, ClaimBackendError> {
        match self.0.as_ref() {
            ClaimAuthority::Local(store) => Ok(store.read(key)),
            ClaimAuthority::Shared(redis) => redis.read(key).await,
        }
    }
}

pub(super) struct Reachability {
    pub(super) flows: Flows,
    pub(super) failure: Arc<OnceCell<FlowError>>,
}

impl LookupServerReachability for Reachability {
    async fn reachable(&self, user_id: &str, server_id: &str) -> bool {
        let users = &self.flows.0.auth.users;
        match users.user_can_reach(user_id, server_id).await {
            Ok(allowed) => allowed,
            Err(error) => {
                // The gateway's boolean port must stop approval before the request returns the reload error.
                self.failure.get_or_init(async || error).await;
                false
            }
        }
    }
}

impl LookupConsentTeams for Users {
    async fn consent_teams(&self, user_id: &str) -> Result<Vec<ConsentTeam>, ReloadUserFailure> {
        let callers = self.0.as_ref().ok_or(ReloadUserFailure::Unavailable)?;
        callers.bridge.subjects.consent_teams(user_id).await
    }
}

impl CredentialRead for Flows {
    async fn credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<OAuthCredentialPayload>, ReadFailure> {
        let tokens = &self.0.auth.tokens;
        let client = tokens.credentials.stores.as_ref().map(RoutedStores::client);
        let rows = McpTableStore::new(client, Arc::clone(&tokens.publish))
            .map_err(|_error| ReadFailure::NoDatabase)?;
        get_user_oauth_credential(&rows, &tokens.credentials.cipher, user_id, server_id)
            .await
            .map_err(|_error| ReadFailure::Failed)
    }
}

pub(super) struct Redirects {
    pub(super) base: Arc<Base>,
    pub(super) allowlists: Arc<RedirectAllowlists>,
}

impl RedirectTrust for Redirects {
    fn validate(&self, parts: &RequestParts, redirect_uri: &str) -> Result<(), TrustRejection> {
        // Base already applied forwarding headers according to the transport peer's trust.
        let base = self.base.request_base_url(parts);
        let origin = RequestOrigin {
            base_url: &base,
            x_forwarded_proto: None,
            x_forwarded_host: None,
            x_forwarded_port: None,
            from_trusted_proxy: false,
        };
        validate_trusted_redirect_uri(&origin, "", redirect_uri, &self.allowlists).map_err(
            |rejected| {
                let failure = redirect_rejection(&rejected);
                TrustRejection {
                    status: failure.status,
                    detail: failure.detail,
                }
            },
        )
    }
}

pub(super) struct TemporaryServers(pub(super) Arc<Sessions>);

impl SessionLookup for TemporaryServers {
    type Error = <Sessions as SessionLookup>::Error;

    fn lookup_temporary_server(
        &self,
        server_id: &str,
        auth: &UserAPIKeyAuth,
        client_ip: Option<&str>,
        registry: &SharedRegistry,
    ) -> impl Future<Output = Result<MCPServer, Self::Error>> + Send {
        self.0
            .lookup_temporary_server(server_id, auth, client_ip, registry)
    }
}

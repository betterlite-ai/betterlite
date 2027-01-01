mod tests;

use crate::app::mcp::{identity::Callers, tokens::binding::Binding};
use betterlite_auth::{
    admitted_user::{AdmittedUserError, AdmittedUserReload},
    auth_key_lookup::{HashedKeyAuthenticator, KeyAuthenticator},
    resolved_key::auth::UserAPIKeyAuth,
    source_auth::source_identity,
};
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::{
    bridge_mint::{
        error::BridgeMintError,
        finish::{BridgeMintReady, BridgeRefreshReady, BridgeTokenBody, finish_bridge_mint},
        grant::TokenResponse,
    },
    gateway_dcr::oauth_error::OauthError,
    oauth_identity_binding::{
        BindingDenied, EnforceCall, IdentityClock, JsonGet, JsonGetError, enforce::IdentityBinder,
        jwks::IssuerJwks,
    },
    oauth_state::sealed::BridgeAuthorizationCode,
    server_record::{MCPOAuthIdentityBinding, MCPServer},
    session_admission::auth::byok_session_auth,
    ui_session::ContextServers as _,
};
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::NonceSource;
use betterlite_server_mcp::mcp::{
    active_subjects::classify::GatewayCredential as _,
    auth_flows::{BridgeMint, IdentityBinding, UserAccess},
    bridge_prepare::{mint::MintPreparation as _, refresh::RefreshPreparation as _},
    oauth_routes::ports::{FlowError, RequestParts},
};
use chrono::{DateTime, Utc};
use http::{Method, StatusCode, header};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone)]
pub struct Users(pub Option<Arc<Callers>>);

async fn admitted(callers: &Callers, user_id: &str) -> Result<UserAPIKeyAuth, AdmittedUserError> {
    let reload = AdmittedUserReload {
        users: callers.users.clone(),
        team_limits: callers.sources.as_ref().clone(),
    };
    reload.reload(user_id, false).await
}
impl UserAccess for Users {
    async fn session_user_id(&self, request: &RequestParts) -> Option<String> {
        let subjects = &self.0.as_ref()?.bridge.subjects;
        let master = subjects.settings.master_key.as_ref()?;
        // Only a database-free server skips revocation checks. A missing reader must fail the key lookup.
        let store = &subjects.store;
        let lookup = store.database.as_ref().map(|_| HashedKeyAuthenticator {
            lookups: Arc::clone(&store.key_lookups),
        });
        let authenticator = lookup
            .as_ref()
            .map(|reader| -> &dyn KeyAuthenticator { reader });
        let cookies = request
            .headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .collect::<Vec<_>>()
            .join("; ");
        let auth = byok_session_auth(Some(&cookies), master, authenticator, subjects.clock.now())
            .await
            .ok()?;
        source_identity(&auth).user_id.map(str::to_owned)
    }
    async fn authorize_credential_user(
        &self,
        request: &RequestParts,
        server_id: &str,
    ) -> Option<String> {
        let method = request.method.parse::<Method>().ok()?;
        let writes = &self.0.as_ref()?.writes;
        let check = writes.authorize_oauth_credential_request(&request.headers, &method, server_id);
        Box::pin(check).await
    }
    async fn uses_gateway_credential(&self, request: &RequestParts) -> bool {
        let Some(callers) = &self.0 else {
            // An unavailable credential check must never fall back to a browser cookie.
            return true;
        };
        let active = &callers.writes.subjects;
        active.uses_gateway_credential(&request.headers).await
    }
    async fn extract_user_id(&self, request: &RequestParts) -> Option<String> {
        let method = request.method.parse::<Method>().ok()?;
        let writes = &self.0.as_ref()?.writes;
        writes.extract_user_id(&request.headers, &method).await
    }
    async fn can_store_credential(
        &self,
        request: &RequestParts,
        admitted_user_id: Option<&str>,
        server_id: &str,
    ) -> bool {
        let Some(user_id) = admitted_user_id else {
            let check = self.authorize_credential_user(request, server_id);
            return Box::pin(check).await.is_some();
        };
        let Some(callers) = &self.0 else { return false };
        let Ok(auth) = admitted(callers, user_id).await else {
            return false;
        };
        Box::pin(callers.writes.can_store_oauth_credential(&auth, server_id)).await
    }
    async fn user_can_reach(&self, user_id: &str, server_id: &str) -> Result<bool, FlowError> {
        let unavailable = || FlowError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: Json::Text("MCP access unavailable".to_owned()),
        };
        let callers = self.0.as_ref().ok_or_else(unavailable)?;
        let auth = match admitted(callers, user_id).await {
            Ok(identity) => identity,
            Err(AdmittedUserError::InvalidCredential) => return Ok(false),
            Err(error) => {
                return Err(FlowError {
                    status: StatusCode::from_u16(error.status())
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    detail: Json::Text(error.to_string()),
                });
            }
        };
        let access = callers.sources.allowed_servers(&auth);
        let allowed = access.await.map_err(|_error| unavailable())?;
        Ok(allowed.iter().any(|id| id == server_id))
    }
}

pub struct Bridge<N> {
    pub users: Users,
    pub nonces: N,
}
impl<N: NonceSource + Send + Sync> BridgeMint for Bridge<N> {
    async fn prepare_mint(
        &self,
        request: &RequestParts,
        server: &MCPServer,
        identity: Option<&BridgeAuthorizationCode>,
    ) -> Result<BridgeMintReady, OauthError> {
        let Some(callers) = &self.users.0 else {
            return Err(BridgeMintError::IdentityUnavailable.to_oauth_error());
        };
        let id = &server.fields.server_id;
        let user = identity.map(|code| code.litellm_user_id.as_str());
        let mint = callers
            .bridge
            .prepare_bridge_mint(&request.headers, id, user);
        mint.await.map_err(BridgeMintError::to_oauth_error)
    }
    async fn prepare_refresh(
        &self,
        server: &MCPServer,
        refresh_token: Option<&str>,
    ) -> Result<BridgeRefreshReady, OauthError> {
        let Some(callers) = &self.users.0 else {
            return Err(BridgeMintError::IdentityUnavailable.to_oauth_error());
        };
        let bridge = &callers.bridge;
        let now = bridge.subjects.clock.now();
        let refresh = bridge.prepare_bridge_refresh(&server.fields.server_id, refresh_token, now);
        refresh.await.map_err(BridgeMintError::to_oauth_error)
    }
    fn finish_mint(
        &self,
        ready: &BridgeMintReady,
        server: &MCPServer,
        token_response: &TokenResponse,
        now: DateTime<Utc>,
    ) -> Result<BridgeTokenBody, OauthError> {
        let id = &server.fields.server_id;
        finish_bridge_mint(ready, id, token_response, now, &self.nonces)
            .map_err(BridgeMintError::to_oauth_error)
    }
}

pub struct Proof {
    pub binding: Arc<Binding>,
    pub clock: IdentityClock,
}

// The refresh-only binding port drops the nonce. Give the full binder the same cached issuer keys.
struct Keys<'call> {
    policy: &'call MCPOAuthIdentityBinding,
    binding: &'call Binding,
}
impl JsonGet for Keys<'_> {
    async fn get_json(&self, url: &str) -> Result<JsonValue, JsonGetError> {
        let policy = self.policy;
        let (key, value) =
            if policy.jwks_url.as_deref().is_none_or(str::is_empty) && url != policy.issuer {
                ("jwks_uri", JsonValue::String(policy.issuer.clone()))
            } else {
                let fetched = self.binding.jwks.issuer_keys(policy).await;
                let keys = fetched.map_err(|error| JsonGetError {
                    message: error.to_string(),
                })?;
                ("keys", JsonValue::Array(keys))
            };
        Ok(JsonValue::Object(BTreeMap::from([(key.to_owned(), value)])))
    }
}
impl IdentityBinding for Proof {
    async fn enforce_oauth_identity_binding(
        &self,
        call: &EnforceCall<'_>,
    ) -> Result<Option<String>, BindingDenied> {
        let Some(policy) = &call.server.fields.oauth_identity_binding else {
            return Ok(None);
        };
        let binding = self.binding.as_ref();
        let jwks = IssuerJwks::new(Keys { policy, binding }, Arc::clone(&self.clock));
        let binder = IdentityBinder::new(jwks, binding, binding, Arc::clone(&self.clock));
        binder.enforce_oauth_identity_binding(call).await
    }
}

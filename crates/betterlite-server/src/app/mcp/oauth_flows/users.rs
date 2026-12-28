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
        BindingDenied, EnforceCall, JsonGet, JsonGetError, enforce::IdentityBinder,
        jwks::IssuerJwks,
    },
    oauth_state::sealed::BridgeAuthorizationCode,
    server_record::{MCPOAuthIdentityBinding, MCPServer},
    session_admission::auth::byok_session_auth,
    ui_session::ContextServers as _,
};
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::OsNonces;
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
        let keys = &subjects.store.key_lookups;
        let lookup = keys.reader.as_ref().map(|_| HashedKeyAuthenticator {
            lookups: Arc::clone(keys),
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
        self.0
            .as_ref()?
            .writes
            .authorize_oauth_credential_request(&request.headers, &method, server_id)
            .await
    }

    async fn uses_gateway_credential(&self, request: &RequestParts) -> bool {
        let Some(callers) = &self.0 else {
            // An unavailable credential check must never fall back to a browser cookie.
            return true;
        };
        callers
            .writes
            .subjects
            .uses_gateway_credential(&request.headers)
            .await
    }

    async fn extract_user_id(&self, request: &RequestParts) -> Option<String> {
        let method = request.method.parse::<Method>().ok()?;
        self.0
            .as_ref()?
            .writes
            .extract_user_id(&request.headers, &method)
            .await
    }

    async fn can_store_credential(
        &self,
        request: &RequestParts,
        admitted_user_id: Option<&str>,
        server_id: &str,
    ) -> bool {
        let Some(user_id) = admitted_user_id else {
            return self
                .authorize_credential_user(request, server_id)
                .await
                .is_some();
        };
        let Some(callers) = &self.0 else { return false };
        let Ok(auth) = admitted(callers, user_id).await else {
            return false;
        };
        callers
            .writes
            .can_store_oauth_credential(&auth, server_id)
            .await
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
        let allowed = callers
            .sources
            .allowed_servers(&auth)
            .await
            .map_err(|_error| unavailable())?;
        Ok(allowed.iter().any(|id| id == server_id))
    }
}

impl BridgeMint for Users {
    async fn prepare_mint(
        &self,
        request: &RequestParts,
        server: &MCPServer,
        identity: Option<&BridgeAuthorizationCode>,
    ) -> Result<BridgeMintReady, OauthError> {
        let callers = self
            .0
            .as_ref()
            .ok_or_else(|| BridgeMintError::IdentityUnavailable.to_oauth_error())?;
        callers
            .bridge
            .prepare_bridge_mint(
                &request.headers,
                &server.fields.server_id,
                identity.map(|code| code.litellm_user_id.as_str()),
            )
            .await
            .map_err(BridgeMintError::to_oauth_error)
    }

    async fn prepare_refresh(
        &self,
        server: &MCPServer,
        refresh_token: Option<&str>,
    ) -> Result<BridgeRefreshReady, OauthError> {
        let callers = self
            .0
            .as_ref()
            .ok_or_else(|| BridgeMintError::IdentityUnavailable.to_oauth_error())?;
        let bridge = &callers.bridge;
        bridge
            .prepare_bridge_refresh(
                &server.fields.server_id,
                refresh_token,
                bridge.subjects.clock.now(),
            )
            .await
            .map_err(BridgeMintError::to_oauth_error)
    }

    fn finish_mint(
        &self,
        ready: &BridgeMintReady,
        server: &MCPServer,
        token_response: &TokenResponse,
        now: DateTime<Utc>,
    ) -> Result<BridgeTokenBody, OauthError> {
        finish_bridge_mint(
            ready,
            &server.fields.server_id,
            token_response,
            now,
            &OsNonces,
        )
        .map_err(BridgeMintError::to_oauth_error)
    }
}

pub struct Proof(pub Arc<Binding>);

// The refresh-only binding port drops the nonce. Give the full binder the same cached issuer keys.
struct Keys<'call> {
    policy: &'call MCPOAuthIdentityBinding,
    binding: &'call Binding,
}

impl JsonGet for Keys<'_> {
    async fn get_json(&self, url: &str) -> Result<JsonValue, JsonGetError> {
        let policy = self.policy;
        if policy.jwks_url.as_deref().is_none_or(str::is_empty) && url != policy.issuer {
            let location = JsonValue::String(policy.issuer.clone());
            return Ok(JsonValue::Object(BTreeMap::from([(
                "jwks_uri".to_owned(),
                location,
            )])));
        }
        let keys = self
            .binding
            .jwks
            .issuer_keys(policy)
            .await
            .map_err(|error| JsonGetError {
                message: error.to_string(),
            })?;
        Ok(JsonValue::Object(BTreeMap::from([(
            "keys".to_owned(),
            JsonValue::Array(keys),
        )])))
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
        let binding = self.0.as_ref();
        let jwks = IssuerJwks::new(Keys { policy, binding }, Arc::new(Utc::now));
        let binder = IdentityBinder::new(jwks, binding, binding, Arc::new(Utc::now));
        binder.enforce_oauth_identity_binding(call).await
    }
}

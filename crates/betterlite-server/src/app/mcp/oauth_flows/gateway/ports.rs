use super::OsEntropy;
use crate::app::mcp::identity::Gateway;
use crate::app::mcp::oauth_flows::users::Users;
use aws_lc_rs::rand::fill;
use axum::body::Bytes;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use betterlite_auth::{
    auth_errors::conversion::AuthFailure, resolved_key::auth::UserAPIKeyAuth,
    source_auth::source_identity,
};
use betterlite_core::api::request_destination::RequestData;
use betterlite_mcp::{
    gateway_authorize::reply::{ConsentPage, FlowTokenSource, RenderConsentPage},
    gateway_dcr::ports::{
        MintProxyCredential, MintedProxyCredential, ProxyCredentialMintFailure, ReloadUser,
        ReloadUserFailure,
    },
    idp_token_exchange::{
        AuthorizeSubjectToken, AuthorizedSubject, DenialSource, EXCHANGE_ROUTE, SubjectTokenDenial,
        TokenExchangeInputs, TokenExchangePrerequisites,
    },
};
use betterlite_server_management::cli_login_pages::{
    ConsentPage as NativePage, render_consent_page,
};
use betterlite_server_mcp::mcp::{
    auth_flows::Random,
    credential_write::{AuthRequest, JwtAdmission as _},
    live_admission::AdmissionRequest,
    oauth_routes::ports::{RequestParts, RouteAuth},
    request_admission::{AuthFailure as Denied, KeyAuthenticator},
};
use http::{HeaderMap, Method};
use secrecy::SecretString;

impl Random for OsEntropy {
    fn url_safe_token(&self, bytes: usize) -> String {
        let mut random = vec![0_u8; bytes];
        if let Err(error) = fill(&mut random) {
            tracing::error!(%error, "OAuth random source failed");
            return String::new();
        }
        URL_SAFE_NO_PAD.encode(random)
    }
}

impl FlowTokenSource for OsEntropy {
    fn fresh_token(&self) -> String {
        self.url_safe_token(24)
    }
}

pub struct Consent(pub i64);

impl RenderConsentPage for Consent {
    fn render(&self, page: ConsentPage<'_>) -> String {
        render_consent_page(NativePage {
            client_origin: page.client_origin,
            user_id: page.user_id,
            teams: page.teams,
            flow_handle: page.flow_handle,
            complete_url: page.complete_url,
            cli_expiration_hours: self.0,
        })
    }
}

impl ReloadUser for Users {
    async fn reload_user(&self, user_id: &str) -> Option<ReloadUserFailure> {
        let Some(callers) = &self.0 else {
            return Some(ReloadUserFailure::Unavailable);
        };
        callers.bridge.subjects.reload_user(user_id).await
    }
}

impl MintProxyCredential for Users {
    async fn mint(
        &self,
        user_id: &str,
        team_id: Option<&str>,
    ) -> Result<MintedProxyCredential, ProxyCredentialMintFailure> {
        let Some(callers) = &self.0 else {
            return Err(ProxyCredentialMintFailure::Unavailable);
        };
        callers.bridge.subjects.mint(user_id, team_id).await
    }
}

pub struct Exchange(pub TokenExchangePrerequisites);

impl TokenExchangeInputs for Exchange {
    fn prerequisites(&self) -> TokenExchangePrerequisites {
        self.0
    }
}

impl AuthorizeSubjectToken for Users {
    type Context = HeaderMap;
    async fn authorize(
        &self,
        subject_token: &str,
        headers: &HeaderMap,
    ) -> Result<AuthorizedSubject, SubjectTokenDenial> {
        let callers = self.0.as_ref().ok_or_else(|| SubjectTokenDenial {
            source: DenialSource::Http { status: 503 },
            reason: "JWT service unavailable".to_owned(),
            database_cause: None,
        })?;
        let request = AuthRequest {
            headers,
            method: &Method::POST,
            write_route: Some(EXCHANGE_ROUTE),
        };
        let supplied = SecretString::from(subject_token);
        let proof = callers.bridge.jwt.authorize(&supplied, request).await;
        let auth = proof.map_err(|error| SubjectTokenDenial {
            source: DenialSource::Plain,
            reason: error.to_string(),
            database_cause: None,
        })?;
        let identity = source_identity(&auth.key);
        Ok(AuthorizedSubject {
            user_id: identity.user_id.map(str::to_owned),
            team_id: identity.team_id.map(str::to_owned),
            agent_id: identity.agent_id.map(str::to_owned),
        })
    }
}

impl RouteAuth for Gateway {
    async fn authenticate(
        &self,
        request: &RequestParts,
        api_key: &str,
        request_data: &RequestData,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let invalid = |message| AuthFailure::Other {
            message,
            param: None,
        };
        let method = request
            .method
            .parse::<Method>()
            .map_err(|error| invalid(error.to_string()))?;
        let body = serde_json::to_vec(request_data).map_err(|error| invalid(error.to_string()))?;
        let admission = AdmissionRequest {
            route: request.uri.path().to_owned(),
            headers: request.headers.clone(),
            client_ip: request.client_ip.clone(),
            method,
            body: Bytes::from(body),
        };
        KeyAuthenticator::authenticate(self, api_key, &admission)
            .await
            .map_err(|error| {
                let status_code = match &error {
                    Denied::Http { status, .. } => *status,
                    Denied::Proxy { code, .. } => code
                        .as_deref()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(401),
                    Denied::Unclassified(_) => 503,
                };
                AuthFailure::Http {
                    detail: error.to_string(),
                    param: None,
                    status_code,
                    invalid_virtual_key: false,
                }
            })
    }
}

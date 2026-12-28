mod tests;
use super::OsEntropy;
use crate::app::mcp::oauth_flows::request::Current;
use crate::app::mcp::oauth_flows::users::Users;
use crate::auth::{
    auth_errors::raised_exception,
    auth_model_patterns::ModelAccessRejection,
    failures::{StageFailure, stage_failure_response},
};
use crate::state::ServerState;
use crate::virtual_key_auth::{Denied, authorize};
use aws_lc_rs::rand::fill;
use axum::body::Body;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use betterlite_auth::{
    auth_backend_dispatch::{errors, ports::RequestContext},
    auth_errors::conversion::{AuthFailure, as_proxy_exception},
    resolved_key::auth::UserAPIKeyAuth,
    source_auth::source_identity,
};
use betterlite_core::api::request_destination::RequestData;
use betterlite_http::proxy::outbound::text_headers;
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
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::cli_login_pages::{
    ConsentPage as NativePage, render_consent_page,
};
use betterlite_server_mcp::mcp::{
    auth_flows::Random,
    oauth_routes::ports::{RequestParts, RouteAuth},
};
use http::{HeaderValue, Request, header};
use secrecy::SecretString;
use std::sync::{Arc, Weak};
use tokio::sync::OnceCell;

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

#[derive(Clone)]
pub struct Access {
    pub state: Arc<OnceCell<Weak<ServerState>>>,
    pub current: Current,
}

impl AuthorizeSubjectToken for Access {
    type Context = Current;

    async fn authorize(
        &self,
        subject_token: &str,
        current: &Current,
    ) -> Result<AuthorizedSubject, SubjectTokenDenial> {
        let unavailable = || SubjectTokenDenial {
            source: DenialSource::Http { status: 503 },
            reason: "JWT service unavailable".to_owned(),
            database_cause: None,
        };
        let facts = current().ok_or_else(unavailable)?;
        let state = self
            .state
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(unavailable)?;
        state
            .jwt_auth
            .install(&state)
            .await
            .map_err(|error| denial(*error))?;
        let ports = state.auth_backend_dispatch.ports();
        let backend = ports.backend.ok_or_else(unavailable)?;
        let empty = JsonObject::new();
        let request = RequestContext {
            route: EXCHANGE_ROUTE,
            method: Some("POST"),
            headers: &text_headers(&facts.parts.headers),
            body: &empty,
            query: &empty,
        };
        let authorized = backend
            .jwt(SecretString::from(subject_token), request)
            .await
            .map_err(|error| denial(*errors::denied(error)))?;
        let identity = source_identity(&authorized.token);
        Ok(AuthorizedSubject {
            user_id: identity.user_id.map(str::to_owned),
            team_id: identity.team_id.map(str::to_owned),
            agent_id: identity.agent_id.map(str::to_owned),
        })
    }
}

// B4663 logs the reason. Keep request and database details out of it.
fn denial(failure: AuthFailure) -> SubjectTokenDenial {
    let mut refused = SubjectTokenDenial {
        source: DenialSource::Plain,
        reason: "JWT authorization failed".to_owned(),
        database_cause: None,
    };
    match failure {
        AuthFailure::Database(cause) => refused.database_cause = Some(cause),
        AuthFailure::Http { status_code, .. }
        | AuthFailure::ModelAccessDenied { status_code, .. } => {
            refused.source = DenialSource::Http {
                status: status_code,
            };
        }
        AuthFailure::Proxy { exception, .. } => {
            refused.source = DenialSource::Proxy {
                code: exception.code,
            };
        }
        AuthFailure::BudgetExceeded { .. } | AuthFailure::Other { .. } => {
            let code = as_proxy_exception(&failure).exception().code.clone();
            refused.source = DenialSource::Proxy { code };
        }
    }
    refused
}

fn rejection(denied: &Denied) -> AuthFailure {
    let failure = denied.failure.as_deref();
    if let Some(StageFailure::ResolvedKey(failed)) = failure {
        return failed.source.as_ref().clone();
    }
    let raised = if let Some(StageFailure::AuthAdmission(error)) = failure {
        Some(error.as_ref().clone())
    } else if let Some(StageFailure::ModelAccess(model)) = failure
        && let ModelAccessRejection::Denied(error) = model.as_ref()
    {
        Some(error.as_proxy_exception().clone())
    } else {
        failure.and_then(raised_exception)
    };
    if let Some(exception) = raised {
        return AuthFailure::Proxy {
            exception,
            invalid_virtual_key: false,
        };
    }
    AuthFailure::Http {
        detail: "OAuth authentication failed".to_owned(),
        param: None,
        status_code: denied.response.status().as_u16(),
        invalid_virtual_key: false,
    }
}

impl Access {
    fn request(
        &self,
        request: &RequestParts,
        api_key: &str,
        body: Body,
    ) -> Result<Request<Body>, http::Error> {
        let mut original = if let Some(facts) = (self.current)() {
            Request::from_parts(facts.parts.clone(), body)
        } else {
            let mut raw = Request::builder()
                .uri(&request.uri)
                .method(request.method.as_str())
                .body(body)?;
            raw.headers_mut().clone_from(&request.headers);
            raw
        };
        // B4719 can lend a UI cookie key. Introspection only reads original headers.
        if request.uri.path() != "/introspect" && !api_key.is_empty() {
            let mut bearer = HeaderValue::from_str(api_key)?;
            bearer.set_sensitive(true);
            original.headers_mut().insert(header::AUTHORIZATION, bearer);
        }
        Ok(original)
    }
}

impl RouteAuth for Access {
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
        let unavailable = || *errors::missing("OAuth authentication unavailable");
        let state = self
            .state
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(unavailable)?;
        let body = serde_json::to_vec(request_data).map_err(|error| invalid(error.to_string()))?;
        let mut original = self
            .request(request, api_key, Body::from(body))
            .map_err(|error| invalid(error.to_string()))?;
        original.extensions_mut().insert(Arc::clone(&state));
        let master = state.config.general_settings.master_key.clone();
        let check = authorize(state, master, original, stage_failure_response);
        let checked = Box::pin(check)
            .await
            .map_err(|refused| rejection(&refused))?;
        checked
            .extensions()
            .get::<UserAPIKeyAuth>()
            .cloned()
            .ok_or_else(unavailable)
    }
}

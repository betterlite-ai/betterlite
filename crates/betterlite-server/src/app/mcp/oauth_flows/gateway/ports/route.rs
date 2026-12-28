use super::{Access, Arc, AuthFailure, errors::missing};
use crate::auth::auth_headers::lowercased_headers;
use crate::auth::{auth_identity::AuthContext, failures::stage_failure_response};
use crate::virtual_key_auth::{BrowserKey, PopulatedRequest, authorize, request_route};
use axum::body::{Body, to_bytes};
use axum::response::Response;
use betterlite_auth::auth_errors::request_state::DeferredBody;
use betterlite_auth::auth_headers::credential::custom_key_header;
use betterlite_auth::bearer_credentials::get_bearer_token;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::{openai::body::OpenaiErrorBody, proxy_exception::ProxyException};
use betterlite_server_mcp::mcp::oauth_routes::ports::{RequestParts, RouteAuth};
use http::Request;
use serde::Deserialize;
use std::collections::BTreeMap;
#[derive(Deserialize)]
struct Envelope {
    error: OpenaiErrorBody,
}
// Denied.failure precedes the failure hook and deferred parse errors. Only the response is final.
pub(super) async fn rejection(response: Response) -> AuthFailure {
    let status_code = response.status().as_u16();
    if let Ok(bytes) = to_bytes(response.into_body(), ApiLimits::default().max_json_bytes).await
        && let Ok(Envelope { error }) = serde_json::from_slice(&bytes)
        && let (Some(message), Some(kind), Some(code)) = (error.message, error.kind, error.code)
    {
        let exception = ProxyException {
            message,
            error_type: kind,
            param: error.param,
            openai_code: Some(code),
            code: status_code.to_string(),
            headers: BTreeMap::new(),
            provider_specific_fields: BTreeMap::new(),
        };
        return AuthFailure::Proxy {
            exception,
            invalid_virtual_key: false,
        };
    }
    AuthFailure::Http {
        detail: "OAuth authentication failed".to_owned(),
        param: None,
        status_code,
        invalid_virtual_key: false,
    }
}
impl Access {
    fn original(&self, snapshot: &RequestParts) -> Result<Request<Body>, http::Error> {
        if let Some(facts) = (self.current)() {
            return Ok(facts.request.clone().map(Body::from));
        }
        // Direct port calls have only the snapshot and the already populated fields.
        let mut request = Request::builder()
            .method(snapshot.method.as_str())
            .uri(&snapshot.uri)
            .body(Body::empty())?;
        request.headers_mut().clone_from(&snapshot.headers);
        Ok(request)
    }
}
impl RouteAuth for Access {
    async fn authenticate(
        &self,
        request: &RequestParts,
        api_key: &str,
        request_data: &RequestData,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let unavailable = || *missing("OAuth authentication unavailable");
        let owner = self.state.get().ok_or_else(unavailable)?;
        let state = owner.upgrade().ok_or_else(unavailable)?;
        let raw = self.original(request).map_err(|_| unavailable())?;
        let (mut parts, body) = raw.into_parts();
        let route = request_route(&parts);
        parts.extensions.insert(Arc::clone(&state));
        let browser = matches!(route.rsplit('/').next(), Some("authorize" | "token"));
        if browser || parts.extensions.get::<UserAPIKeyAuth>().is_none() {
            parts.extensions.remove::<AuthContext>();
        }
        if browser {
            let settings = &state.auth_headers.settings;
            let selected = match settings.custom_key_header_name.as_deref() {
                Some(name) => custom_key_header(&lowercased_headers(&parts.headers), name),
                None => get_bearer_token(api_key).unwrap_or_default(),
            };
            parts.extensions.insert(BrowserKey(selected));
        }
        if browser || !request_data.is_empty() {
            let parsed = DeferredBody {
                body: request_data.clone(),
                parse_failure: None,
            };
            parts.extensions.insert(PopulatedRequest { route, parsed });
        }
        let input = Request::from_parts(parts, body);
        let master = state.config.general_settings.master_key.clone();
        let check = authorize(state, master, input, stage_failure_response);
        let checked = match Box::pin(check).await {
            Ok(authenticated) => authenticated,
            Err(refused) => return Err(rejection(*refused.response).await),
        };
        let token = checked.extensions().get::<UserAPIKeyAuth>();
        token.cloned().ok_or_else(unavailable)
    }
}

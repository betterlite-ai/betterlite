use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::credentials::{CredentialItem, CredentialValue};
use betterlite_db::budget_permission_rows::JsonData;
use secrecy::SecretString;

use super::helpers::{
    CURSOR_MISSING_KEY, DEFAULT_CURSOR_BASE, RouteResult, authorization_header, cursor_basic_auth,
    detail_response, environment_base, provider_target,
};
use super::router::CommonRoutesDeps;
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};
use crate::passthrough_openai_routes::ports::{RouteCall, RouteParams};

struct CursorCredential {
    api_key: Option<SecretString>,
    api_base: Option<String>,
}

// the text a credential value holds, when the config stores one
fn credential_text(value: Option<&CredentialValue>) -> Option<String> {
    match value?.expose_json() {
        JsonData::String(text) => Some(text),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => None,
    }
}

// the credential_list walk stops at the first cursor entry, which may carry no api_key
fn cursor_credential(credentials: &[CredentialItem]) -> Option<CursorCredential> {
    let item = credentials.iter().find(|item| {
        matches!(
            item.credential_info.0.get("custom_llm_provider"),
            Some(JsonData::String(provider)) if provider == "cursor"
        )
    })?;
    let api_key = credential_text(item.credential_values.0.get("api_key")).map(SecretString::from);
    let api_base =
        credential_text(item.credential_values.0.get("api_base")).filter(|base| !base.is_empty());
    Some(CursorCredential { api_key, api_base })
}

// cursor_proxy_route: the environment key first, then the first cursor entry of the credential list
pub(super) async fn cursor_route(
    State(deps): State<Arc<CommonRoutesDeps>>,
    Path(endpoint): Path<String>,
    mut request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let (base, upstream_key) = match cursor_upstream(&deps).await {
        Ok(upstream) => upstream,
        Err(response) => return *response,
    };
    let target = match provider_target(&deps, &base, &endpoint) {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let basic = SecretString::from(cursor_basic_auth(&upstream_key));
    let headers = match authorization_header(&basic) {
        Ok(headers) => headers,
        Err(response) => return *response,
    };
    deps.handler
        .call_route(
            RouteParams {
                endpoint,
                target,
                custom_headers: headers,
                is_streaming_request: false,
                custom_llm_provider: Some("cursor".to_owned()),
            },
            RouteCall {
                request: &mut request,
                response: Response::new(Body::empty()),
                key: &key,
            },
        )
        .await
}

// the base and upstream key, the first cursor entry filling in what the environment leaves unset
async fn cursor_upstream(deps: &CommonRoutesDeps) -> RouteResult<(String, SecretString)> {
    let environment = deps.credentials.secrets.environment.lock().await.clone();
    let mut base = environment_base(&environment, "CURSOR_API_BASE", DEFAULT_CURSOR_BASE);
    let mut api_key = match deps.credentials.get_credentials("cursor", None).await {
        Ok(secret) => secret,
        Err(error) => return Err(Box::new(internal_error(&error.to_string()))),
    };
    if api_key.is_none()
        && let Some(record) = cursor_credential(&deps.cursor_credentials)
    {
        api_key = record.api_key;
        if let Some(api_base) = record.api_base {
            base = api_base;
        }
    }
    api_key.map_or_else(
        || {
            Err(Box::new(detail_response(
                StatusCode::UNAUTHORIZED,
                CURSOR_MISSING_KEY,
            )))
        },
        |key| Ok((base, key)),
    )
}

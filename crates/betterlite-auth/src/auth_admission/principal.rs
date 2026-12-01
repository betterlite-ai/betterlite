use http::HeaderMap;
use secrecy::ExposeSecret as _;

use crate::auth_identity::records::{CredentialRef, Principal};
use crate::auth_identity::roles::AuthMethod;
use crate::identity_store::principal::{Projection, principal_from_key};
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::trusted_network::cidr::CidrRanges;
use crate::trusted_network::proxy_utils::proxy_config_from_ranges;
use crate::trusted_network::request::{NetworkRequest, resolve_network_context};

const X_FORWARDED_FOR: &str = "x-forwarded-for";
const X_FORWARDED_PROTO: &str = "x-forwarded-proto";

// The request facts _resolve_request_principal reads besides the resolved token.
pub struct PrincipalRequest<'request> {
    pub peer: Option<&'request str>,
    pub scheme: &'request str,
    pub headers: &'request HeaderMap,
    pub trusted_proxy_ranges: Option<&'request CidrRanges>,
}

// The identity is projected off the key the builder already fetched, so a keyless service account
// still carries its token as subject and credential.
#[must_use]
pub fn resolve_request_principal(
    request: &PrincipalRequest<'_>,
    token: &UserAPIKeyAuth,
) -> Principal {
    let forwarded_for = header_text(request.headers, X_FORWARDED_FOR);
    let forwarded_proto = header_text(request.headers, X_FORWARDED_PROTO);
    let host = header_text(request.headers, http::header::HOST.as_str());
    let network_request = NetworkRequest {
        peer: request.peer,
        x_forwarded_for: forwarded_for.as_deref(),
        x_forwarded_proto: forwarded_proto.as_deref(),
        host: host.as_deref(),
        scheme: request.scheme,
    };
    let config = proxy_config_from_ranges(request.trusted_proxy_ranges);
    let network = resolve_network_context(&network_request, &config);
    let auth_method = auth_method(token);
    let subject = token
        .view
        .token
        .token
        .as_ref()
        .map(|secret| secret.expose_secret().to_owned());
    let credential_ref = CredentialRef {
        key_id: None,
        token_id: subject.clone(),
    };
    principal_from_key(
        token,
        Projection {
            auth_method,
            issuer: None,
            subject_fallback: subject.as_deref(),
            scopes: &[],
            credential_ref: Some(credential_ref),
            network: Some(network),
        },
    )
}

// `AuthMethod.BEARER_JWT if valid_token.jwt_claims else AuthMethod.API_KEY`: an empty claim map is falsy
fn auth_method(token: &UserAPIKeyAuth) -> AuthMethod {
    let claims = token
        .extra
        .jwt_claims
        .as_ref()
        .is_some_and(|claims| !claims.0.is_empty());
    if claims {
        AuthMethod::BearerJwt
    } else {
        AuthMethod::ApiKey
    }
}

// LiteLLM decodes header bytes as latin-1, so every byte keeps the same char code
fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name).map(|value| {
        value
            .as_bytes()
            .iter()
            .map(|byte| char::from(*byte))
            .collect()
    })
}

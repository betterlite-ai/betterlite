use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_team_lookup::error::TeamLookupError;
use crate::end_user_identity::resolve::ResolveError;
use crate::identity_grants::denial::PublicDenial;
use crate::session_token_codec::builders::SessionTokenError;

const UNAUTHORIZED: u16 = 401;
const FORBIDDEN: u16 = 403;

pub(super) const fn other(message: String) -> AuthFailure {
    AuthFailure::Other {
        message,
        param: None,
    }
}

pub(super) fn expired_key(message: &str, param: String) -> AuthFailure {
    AuthFailure::Proxy {
        exception: exception(
            message,
            ProxyErrorTypes::ExpiredKey,
            Some(param),
            UNAUTHORIZED,
        ),
        invalid_virtual_key: false,
    }
}

// resolve_and_validate_end_user_id sits outside the enrichment try, so its failure reaches the handler
pub(super) fn resolve_failure(error: &ResolveError) -> AuthFailure {
    other(error.to_string())
}

// the decrypted blob's secrets stay out of the message, unlike LiteLLM's text
pub(super) fn blob_failure(error: &SessionTokenError) -> AuthFailure {
    other(format!("Invalid hash key. Error: {error}"))
}

pub(super) fn denial_failure(denial: &PublicDenial) -> AuthFailure {
    match denial {
        PublicDenial::UserGone(exception) => AuthFailure::Proxy {
            exception: exception.as_ref().clone(),
            invalid_virtual_key: false,
        },
        PublicDenial::TeamGone(error) => team_failure(error),
        PublicDenial::NotAMember { .. } => AuthFailure::Http {
            detail: denial.to_string(),
            param: None,
            status_code: FORBIDDEN,
            invalid_virtual_key: false,
        },
    }
}

fn team_failure(error: &TeamLookupError) -> AuthFailure {
    match error.http() {
        Some((status_code, _detail)) => AuthFailure::Http {
            detail: error.to_string(),
            param: None,
            status_code,
            invalid_virtual_key: false,
        },
        None => other(error.to_string()),
    }
}

fn exception(
    message: &str,
    error_type: ProxyErrorTypes,
    param: Option<String>,
    status: u16,
) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: error_type.to_string(),
        param,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

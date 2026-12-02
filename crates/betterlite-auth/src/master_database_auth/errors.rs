use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::errors::other;

// a nonstring configured master is a 500 before any credential comparison happens
pub(super) fn invalid_master_type(kind: &str) -> AuthFailure {
    AuthFailure::Http {
        detail: format!("Master key must be a valid string. Current type=<class '{kind}'>"),
        param: None,
        status_code: 500,
        invalid_virtual_key: false,
    }
}

// a nonmaster request to a master-only route is a plain Exception, not a ProxyException
pub(super) fn master_only_route(route: &str) -> AuthFailure {
    other(format!(
        "Tried to access route={route}, which is only for MASTER KEY"
    ))
}

// the malformed key 401 carries the invalid-key provenance B744 stamps at its raise site
pub(super) const fn invalid_prefix(detail: String) -> AuthFailure {
    AuthFailure::Http {
        detail,
        param: None,
        status_code: 401,
        invalid_virtual_key: true,
    }
}

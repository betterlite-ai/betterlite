use std::collections::BTreeMap;

use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::KeyBudgetError;
use crate::auth_key_budgets::spend::SpendReadError;
use crate::current_spend::{BUDGET_UNVERIFIABLE_DETAIL, CurrentSpendError};

const UNAUTHORIZED: u16 = 401;

// a plain Exception reaches the wire with "Authentication Error, " in front and a null param
pub(crate) fn other(message: String) -> AuthFailure {
    AuthFailure::Other {
        message,
        param: None,
    }
}

// LiteLLM hands every other exception straight to the handler, which keeps its own text and 401
pub(super) fn class_failure(error: &ErrorClass) -> AuthFailure {
    match error {
        ErrorClass::BudgetExceeded(details) => AuthFailure::BudgetExceeded {
            message: class_message(error),
            status_code: Some(details.status_code),
            llm_provider: details.provider.clone(),
        },
        ErrorClass::Authentication(_)
        | ErrorClass::NotFound(_)
        | ErrorClass::PermissionDenied(_)
        | ErrorClass::BadRequest(_)
        | ErrorClass::UnprocessableEntity(_)
        | ErrorClass::Timeout(_)
        | ErrorClass::RateLimit(_)
        | ErrorClass::ContextWindowExceeded(_)
        | ErrorClass::ContentPolicyViolation(_)
        | ErrorClass::ServiceUnavailable(_)
        | ErrorClass::BadGateway(_)
        | ErrorClass::InternalServer(_)
        | ErrorClass::Api(_)
        | ErrorClass::ApiConnection(_)
        | ErrorClass::ApiResponseValidation(_)
        | ErrorClass::JsonSchemaValidation(_)
        | ErrorClass::UnsupportedParams(_)
        | ErrorClass::GuardrailRaised(_)
        | ErrorClass::MidStreamFallback(_)
        | ErrorClass::Unclassified(_) => other(class_message(error)),
    }
}

// a key-budget denial keeps its status; the reader and window failures keep the handler's 401
pub(super) fn key_budget_failure(error: KeyBudgetError) -> AuthFailure {
    match &error {
        KeyBudgetError::Denied(denial) => AuthFailure::BudgetExceeded {
            message: denial.message.clone(),
            status_code: Some(denial.status_code),
            llm_provider: String::new(),
        },
        KeyBudgetError::Spend(error) => spend_failure(error),
        KeyBudgetError::Window(_) | KeyBudgetError::Alert(_) => other(error.to_string()),
    }
}

// the proxy's own reader failure mapping: an unverifiable spend keeps its 503, everything else is a 401
pub(super) fn spend_failure(error: &SpendReadError) -> AuthFailure {
    match error {
        CurrentSpendError::Unverifiable { .. } => AuthFailure::Proxy {
            exception: exception(
                BUDGET_UNVERIFIABLE_DETAIL,
                ProxyErrorTypes::AuthError,
                None,
                503,
            ),
            invalid_virtual_key: false,
        },
        CurrentSpendError::Cache(_)
        | CurrentSpendError::Value(_)
        | CurrentSpendError::Batch(_)
        | CurrentSpendError::Reseed(_) => other(error.to_string()),
    }
}

// ProxyException(message=..., type=expired_key, code=401, param=abbreviate_api_key(api_key))
pub(super) fn expired_key(message: String, param: String) -> AuthFailure {
    AuthFailure::Proxy {
        exception: exception(
            message.as_str(),
            ProxyErrorTypes::ExpiredKey,
            Some(param),
            UNAUTHORIZED,
        ),
        invalid_virtual_key: false,
    }
}

// ProxyException(message="No connected db.", type=no_db_connection, code=400, param=None)
pub(crate) fn no_database() -> AuthFailure {
    AuthFailure::Proxy {
        exception: exception(
            "No connected db.",
            ProxyErrorTypes::NoDbConnection,
            None,
            400,
        ),
        invalid_virtual_key: false,
    }
}

// the malformed key 401 carries the invalid-key provenance B744 stamps at its raise site
pub(super) fn invalid_prefix(detail: String) -> AuthFailure {
    AuthFailure::Http {
        detail,
        param: None,
        status_code: UNAUTHORIZED,
        invalid_virtual_key: true,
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

use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::model_effective_fields::error::{ModelFieldError, Refusal};
use crate::model_ptu_pricing::error::PtuPricingError;
use crate::model_write_fields::error::{Detail, ModelWriteError};

// add_new_model's gate details and the one it raises after a swallowed write failure.
pub const DB_NOT_CONNECTED: &str = CommonProxyErrors::DbNotConnectedError.as_str();
pub const STORAGE_DISABLED: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";
pub const WRITE_FAILED: &str =
    "Failed to add model to db. Check your server logs for more details.";

// The B1213 checks are consumed as their refusal shape plus the message the refusal carries.
pub struct CheckRefusal {
    pub message: String,
    pub refusal: Refusal,
}

// add_new_model's outer catch: an HTTPException becomes an auth_error with param "None", a ProxyException is re-raised verbatim.
#[derive(Debug)]
pub struct CreateFailure {
    pub exception: Box<ProxyException>,
}

impl CreateFailure {
    #[must_use]
    pub fn proxy(
        message: String,
        error_type: ProxyErrorTypes,
        status: i64,
        param: Option<String>,
    ) -> Self {
        Self {
            exception: Box::new(ProxyException::new(ProxyExceptionInit {
                message,
                error_type: error_type.to_string(),
                param,
                code: ExceptionCode::Status(status),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            })),
        }
    }

    // the HTTPException branch: type auth_error, the literal param "None" and the exception's status
    #[must_use]
    pub fn http(status: i64, detail: String) -> Self {
        Self::proxy(
            detail,
            ProxyErrorTypes::AuthError,
            status,
            Some("None".to_owned()),
        )
    }

    // can_user_make_model_call and the credential checks raise HTTPExceptions; an admin-only field is a ProxyException the outer catch re-raises verbatim.
    #[must_use]
    pub fn rejection(error: &ModelWriteError) -> Self {
        let Some(rejection) = error.rejection() else {
            return Self::http(400, format!("Authentication Error, {error}"));
        };
        match rejection.detail {
            Detail::Proxy(exception) => Self {
                exception: Box::new(*exception),
            },
            Detail::Message(text) | Detail::Error(text) => {
                Self::http(i64::from(rejection.status.as_u16()), text)
            }
        }
    }

    // The strategy and rate-limit raisers are ProxyExceptions; the PTU raisers are HTTPExceptions that take the auth_error conversion.
    #[must_use]
    pub fn refusal(check: CheckRefusal) -> Self {
        match check.refusal.error_type {
            Some(error_type) => Self::proxy(
                check.message,
                error_type,
                i64::from(check.refusal.status),
                check.refusal.param,
            ),
            None => Self::http(i64::from(check.refusal.status), check.message),
        }
    }
}

#[must_use]
pub fn field_refusal(error: &ModelFieldError) -> CheckRefusal {
    CheckRefusal {
        message: error.to_string(),
        refusal: error.refusal(),
    }
}

#[must_use]
pub fn ptu_refusal(error: &PtuPricingError) -> CheckRefusal {
    CheckRefusal {
        message: error.to_string(),
        refusal: Refusal::from(error),
    }
}

use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::key_access::error::DetailShape;
use crate::key_patch_fields::error::KeyPatchError;
use crate::object_permissions::error::ObjectPermissionError;
use crate::password_policy::error::PasswordError;
use crate::password_policy::error::{ERROR_TYPE as PASSWORD_ERROR_TYPE, PARAM, STATUS};
use crate::ui_sessions::error::UiSessionError;
use crate::user_fields::password::PasswordFieldError;
use crate::user_update::store::WriteFieldsError;

// The two shapes FastAPI's HTTPException detail takes: the string itself, or {"error": message}.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateDetail {
    Text(String),
    Error(String),
}

impl UpdateDetail {
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            // ProxyException stores str(detail), and Python renders a one-entry dict as its repr.
            Self::Error(text) => format!("{{'error': '{text}'}}"),
        }
    }
}

// Every failure the user update raises, kept in the class the route's own except distinguishes.
#[derive(Clone, Debug, thiserror::Error)]
pub enum UserUpdateError {
    #[error("{message}", message = .detail.message())]
    Http { status: u16, detail: UpdateDetail },
    // a plain Exception or ValueError, answered as "Authentication Error, " plus its text
    #[error("{0}")]
    Plain(String),
    #[error(transparent)]
    Proxy(Box<ProxyException>),
}

impl UserUpdateError {
    #[must_use]
    pub fn http(status: u16, text: &str) -> Self {
        Self::Http {
            status,
            detail: UpdateDetail::Text(text.to_owned()),
        }
    }

    #[must_use]
    pub fn http_error(status: u16, message: &str) -> Self {
        Self::Http {
            status,
            detail: UpdateDetail::Error(message.to_owned()),
        }
    }

    // The route's own except: HTTPException keeps its status and detail text, a ProxyException passes through, and everything else is a 400.
    #[must_use]
    pub fn route_exception(&self) -> ProxyException {
        match self {
            Self::Proxy(exception) => exception.as_ref().clone(),
            Self::Http { status, detail } => ProxyException::new(ProxyExceptionInit {
                message: detail.message(),
                error_type: ProxyErrorTypes::AuthError.to_string(),
                param: Some(String::from("None")),
                code: ExceptionCode::Status(i64::from(*status)),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            }),
            Self::Plain(message) => ProxyException::new(ProxyExceptionInit {
                message: format!("Authentication Error, {message}"),
                error_type: ProxyErrorTypes::AuthError.to_string(),
                param: Some(String::from("None")),
                code: ExceptionCode::Status(400),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            }),
        }
    }
}

impl From<ProxyException> for UserUpdateError {
    fn from(exception: ProxyException) -> Self {
        Self::Proxy(Box::new(exception))
    }
}

impl From<DecodeError> for UserUpdateError {
    fn from(error: DecodeError) -> Self {
        Self::Plain(error.to_string())
    }
}

impl From<WriteFieldsError> for UserUpdateError {
    fn from(error: WriteFieldsError) -> Self {
        Self::Plain(error.to_string())
    }
}

impl From<PasswordFieldError> for UserUpdateError {
    fn from(error: PasswordFieldError) -> Self {
        if let PasswordFieldError::Check(policy) = &error {
            return Self::Proxy(Box::new(password_exception(policy)));
        }
        Self::Plain(error.to_string())
    }
}

fn password_exception(policy: &PasswordError) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: policy.to_string(),
        error_type: PASSWORD_ERROR_TYPE.to_owned(),
        param: Some(PARAM.to_owned()),
        code: ExceptionCode::Status(i64::from(STATUS)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

impl From<ManagementGuardError> for UserUpdateError {
    fn from(error: ManagementGuardError) -> Self {
        error.status_code().map_or_else(
            || Self::Plain(error.to_string()),
            |code| Self::http_error(code.as_u16(), &error.to_string()),
        )
    }
}

impl From<UiSessionError> for UserUpdateError {
    fn from(error: UiSessionError) -> Self {
        if let UiSessionError::Password(policy) = &error {
            return Self::Proxy(Box::new(password_exception(policy)));
        }
        Self::Plain(error.to_string())
    }
}

impl From<ObjectPermissionError> for UserUpdateError {
    fn from(error: ObjectPermissionError) -> Self {
        if matches!(&error, ObjectPermissionError::Ambiguous(_)) {
            let status = error.status_code().map_or(400, |code| code.as_u16());
            return Self::http_error(status, &error.to_string());
        }
        Self::Plain(error.to_string())
    }
}

impl From<KeyPatchError> for UserUpdateError {
    fn from(error: KeyPatchError) -> Self {
        match error.response() {
            (Some(status), Some(DetailShape::Error)) => {
                Self::http_error(status, &error.to_string())
            }
            (Some(status), None | Some(DetailShape::Text)) => {
                Self::http(status, &error.to_string())
            }
            (None, _) => Self::Plain(error.to_string()),
        }
    }
}

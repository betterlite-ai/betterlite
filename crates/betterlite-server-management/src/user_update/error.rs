use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_core::duration::error::DurationError;
use betterlite_db::key_user_writes::KeyUserWriteError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::key_access::error::DetailShape;
use crate::key_delegation::error::{DelegationDetail, DelegationError};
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
    // A dependency failure keeps its own type until the route renders the answer.
    #[error("{0}")]
    Decode(#[source] Arc<DecodeError>),
    #[error("{0}")]
    WriteFields(#[source] Arc<WriteFieldsError>),
    #[error("{0}")]
    PasswordField(#[source] Arc<PasswordFieldError>),
    #[error("{0}")]
    Guard(#[source] Arc<ManagementGuardError>),
    #[error("{0}")]
    UiSession(#[source] Arc<UiSessionError>),
    #[error("{0}")]
    ObjectPermission(#[source] Arc<ObjectPermissionError>),
    #[error("{0}")]
    KeyPatch(#[source] Arc<KeyPatchError>),
    #[error("{0}")]
    Delegation(#[source] Arc<DelegationError>),
    #[error("{0}")]
    Database(#[source] Arc<DbError>),
    #[error("{0}")]
    UserRead(#[source] Arc<DbError<RowDecodeError>>),
    #[error("{0}")]
    UserWrite(#[source] Arc<KeyUserWriteError>),
    #[error("{0}")]
    Cache(#[source] Arc<InvalidationError>),
    #[error("{0}")]
    Reset(#[source] Arc<DurationError>),
    // A spend Decimal cannot represent, refused instead of dropped or routed through a float.
    #[error("spend is outside the range betterlite can represent. Received: {received}")]
    SpendRange { received: String },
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

    // The route's own except: HTTPException keeps its status and detail text, a ProxyException passes through, and every dependency failure renders as the class it raises under.
    #[must_use]
    pub fn route_exception(&self) -> ProxyException {
        match self {
            Self::Proxy(exception) => exception.as_ref().clone(),
            Self::Http { status, detail } => detail_exception(*status, detail),
            Self::Plain(message) => plain_exception(message),
            Self::Decode(error) => plain_exception(&error.to_string()),
            Self::WriteFields(error) => plain_exception(&error.to_string()),
            Self::PasswordField(error) => {
                if let PasswordFieldError::Check(policy) = error.as_ref() {
                    password_exception(policy)
                } else {
                    plain_exception(&error.to_string())
                }
            }
            Self::UiSession(error) => {
                if let UiSessionError::Password(policy) = error.as_ref() {
                    password_exception(policy)
                } else {
                    plain_exception(&error.to_string())
                }
            }
            Self::Guard(error) => guard_exception(error),
            Self::ObjectPermission(error) => object_permission_exception(error),
            Self::KeyPatch(error) => key_patch_exception(error),
            Self::Delegation(error) => delegation_exception(error),
            Self::Database(error) => plain_exception(&error.to_string()),
            Self::UserRead(error) => plain_exception(&error.to_string()),
            Self::UserWrite(error) => plain_exception(&error.to_string()),
            Self::Cache(error) => plain_exception(&error.to_string()),
            Self::Reset(error) => plain_exception(&error.to_string()),
            Self::SpendRange { .. } => {
                detail_exception(400_u16, &UpdateDetail::Error(self.to_string()))
            }
        }
    }
}

// A guard failure with an HTTP status keeps the status and the error detail; the rest render plain.
fn guard_exception(error: &ManagementGuardError) -> ProxyException {
    error.status_code().map_or_else(
        || plain_exception(&error.to_string()),
        |code| detail_exception(code.as_u16(), &UpdateDetail::Error(error.to_string())),
    )
}

// An ambiguous MCP grant key answers 400 with the error detail; other permission failures render plain.
fn object_permission_exception(error: &ObjectPermissionError) -> ProxyException {
    if matches!(error, ObjectPermissionError::Ambiguous(_)) {
        return detail_exception(
            error.status_code().map_or(400_u16, |code| code.as_u16()),
            &UpdateDetail::Error(error.to_string()),
        );
    }
    plain_exception(&error.to_string())
}

// The key patch keeps its three shapes: an error detail, a text detail, or a plain 400.
fn key_patch_exception(error: &KeyPatchError) -> ProxyException {
    match error.response() {
        (Some(status), Some(DetailShape::Error)) => {
            detail_exception(status, &UpdateDetail::Error(error.to_string()))
        }
        (Some(status), None | Some(DetailShape::Text)) => {
            detail_exception(status, &UpdateDetail::Text(error.to_string()))
        }
        (None, _) => plain_exception(&error.to_string()),
    }
}

// The delegation refusal keeps its own status and detail shape, rendered only here.
fn delegation_exception(error: &DelegationError) -> ProxyException {
    let detail = match error.detail() {
        DelegationDetail::Message(text) => UpdateDetail::Text(text),
        DelegationDetail::Error(text) => UpdateDetail::Error(text),
    };
    detail_exception(error.status_code().as_u16(), &detail)
}

// The one body FastAPI's HTTPException and the route's own plain failures share.
fn detail_exception(status: u16, detail: &UpdateDetail) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: detail.message(),
        error_type: ProxyErrorTypes::AuthError.to_string(),
        param: Some(String::from("None")),
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// An ordinary exception becomes 400 auth_error with "Authentication Error, " before its text.
fn plain_exception(text: &str) -> ProxyException {
    detail_exception(
        400_u16,
        &UpdateDetail::Text(format!("Authentication Error, {text}")),
    )
}

impl From<ProxyException> for UserUpdateError {
    fn from(exception: ProxyException) -> Self {
        Self::Proxy(Box::new(exception))
    }
}

impl From<DecodeError> for UserUpdateError {
    fn from(error: DecodeError) -> Self {
        Self::Decode(Arc::new(error))
    }
}

impl From<WriteFieldsError> for UserUpdateError {
    fn from(error: WriteFieldsError) -> Self {
        Self::WriteFields(Arc::new(error))
    }
}

impl From<PasswordFieldError> for UserUpdateError {
    fn from(error: PasswordFieldError) -> Self {
        Self::PasswordField(Arc::new(error))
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
        Self::Guard(Arc::new(error))
    }
}

impl From<UiSessionError> for UserUpdateError {
    fn from(error: UiSessionError) -> Self {
        Self::UiSession(Arc::new(error))
    }
}

impl From<ObjectPermissionError> for UserUpdateError {
    fn from(error: ObjectPermissionError) -> Self {
        Self::ObjectPermission(Arc::new(error))
    }
}

impl From<KeyPatchError> for UserUpdateError {
    fn from(error: KeyPatchError) -> Self {
        Self::KeyPatch(Arc::new(error))
    }
}

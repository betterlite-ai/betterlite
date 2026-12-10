use std::collections::BTreeMap;

use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::object_permissions::error::ObjectPermissionError;
use crate::password_policy::error::PasswordError;
use crate::password_policy::error::{ERROR_TYPE as PASSWORD_ERROR_TYPE, PARAM, STATUS};
use crate::ui_sessions::error::UiSessionError;
use crate::user_fields::password::PasswordFieldError;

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
            Self::Error(message) => python_dict_repr(message),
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
    Proxy(#[from] ProxyException),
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
            Self::Proxy(exception) => exception.clone(),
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

// Python's str() of the {"error": ...} detail ProxyException stores: the dict repr with the inner string repr'd.
fn python_dict_repr(message: &str) -> String {
    format!("{{'error': {}}}", python_string_repr(message))
}

fn python_string_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut repr = String::from(quote);
    for character in text.chars() {
        match character {
            _ if character == quote => repr.extend(['\\', quote]),
            _ if character == '\\' || character.is_control() => {
                repr.extend(character.escape_default());
            }
            _ => repr.push(character),
        }
    }
    repr.push(quote);
    repr
}

impl From<DecodeError> for UserUpdateError {
    fn from(error: DecodeError) -> Self {
        Self::Plain(error.to_string())
    }
}

impl From<PasswordFieldError> for UserUpdateError {
    fn from(error: PasswordFieldError) -> Self {
        match error {
            PasswordFieldError::Check(policy) => Self::Proxy(password_exception(&policy)),
            PasswordFieldError::Hash(cause) => Self::Plain(cause.to_string()),
            PasswordFieldError::NotText => {
                Self::Plain(String::from("the password field must be a string"))
            }
        }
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
        match &error {
            ManagementGuardError::BudgetDuration { status, .. } => {
                Self::http_error(u16::from(*status), &error.to_string())
            }
            ManagementGuardError::NonFiniteSpend { .. }
            | ManagementGuardError::EmptyModelName
            | ManagementGuardError::ModelMaxBudget { .. }
            | ManagementGuardError::ModelBudgetDuration { .. }
            | ManagementGuardError::ModelRateLimit { .. }
            | ManagementGuardError::ServiceAccountAnalytics
            | ManagementGuardError::PassthroughRoutes { .. }
            | ManagementGuardError::PassthroughRoutesMetadata { .. }
            | ManagementGuardError::GuardrailsDisabled { .. } => {
                let status = error.status_code().map_or(400, |code| code.as_u16());
                Self::http_error(status, &error.to_string())
            }
            ManagementGuardError::MetadataNotAnObject { .. } => Self::Plain(error.to_string()),
        }
    }
}

impl From<UiSessionError> for UserUpdateError {
    fn from(error: UiSessionError) -> Self {
        match error {
            UiSessionError::Password(policy) => Self::Proxy(password_exception(&policy)),
            cause @ (UiSessionError::DatabaseNotConnected
            | UiSessionError::NotPasswordSession
            | UiSessionError::NotUiSession
            | UiSessionError::MissingIdentity
            | UiSessionError::MissingPassword
            | UiSessionError::WrongCurrentPassword
            | UiSessionError::SamePassword
            | UiSessionError::InvalidMetadata
            | UiSessionError::Body(_)
            | UiSessionError::Fields(_)
            | UiSessionError::Store(_)
            | UiSessionError::Caller(_)) => Self::Plain(cause.to_string()),
        }
    }
}

impl From<ObjectPermissionError> for UserUpdateError {
    fn from(error: ObjectPermissionError) -> Self {
        match &error {
            ObjectPermissionError::Ambiguous(_) => {
                let status = error.status_code().map_or(400, |code| code.as_u16());
                Self::http_error(status, &error.to_string())
            }
            ObjectPermissionError::PrismaClientMissing
            | ObjectPermissionError::Database(_)
            | ObjectPermissionError::Serialization(_)
            | ObjectPermissionError::Document(_)
            | ObjectPermissionError::MissingObjectPermissionId => Self::Plain(error.to_string()),
        }
    }
}

impl From<crate::key_patch_fields::error::KeyPatchError> for UserUpdateError {
    fn from(error: crate::key_patch_fields::error::KeyPatchError) -> Self {
        match &error {
            crate::key_patch_fields::error::KeyPatchError::ImmutableMetadata { .. } => {
                Self::http(400, &error.to_string())
            }
            crate::key_patch_fields::error::KeyPatchError::LoggingMetadata(_) => {
                Self::http_error(400, &error.to_string())
            }
            crate::key_patch_fields::error::KeyPatchError::ServiceAccountTeamRequired
            | crate::key_patch_fields::error::KeyPatchError::NonFiniteBudget { .. }
            | crate::key_patch_fields::error::KeyPatchError::KeyNotFound
            | crate::key_patch_fields::error::KeyPatchError::DatabaseNotConnected
            | crate::key_patch_fields::error::KeyPatchError::RouterWeights(_)
            | crate::key_patch_fields::error::KeyPatchError::ModelBudget(_)
            | crate::key_patch_fields::error::KeyPatchError::ObjectPermission(_)
            | crate::key_patch_fields::error::KeyPatchError::Clock(_)
            | crate::key_patch_fields::error::KeyPatchError::Column(_)
            | crate::key_patch_fields::error::KeyPatchError::Request(_)
            | crate::key_patch_fields::error::KeyPatchError::StoredRow(_)
            | crate::key_patch_fields::error::KeyPatchError::StoredRowShape
            | crate::key_patch_fields::error::KeyPatchError::UnknownColumn { .. }
            | crate::key_patch_fields::error::KeyPatchError::GeneralSettings
            | crate::key_patch_fields::error::KeyPatchError::Database(_)
            | crate::key_patch_fields::error::KeyPatchError::Json(_) => {
                Self::Plain(error.to_string())
            }
        }
    }
}

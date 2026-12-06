use betterlite_error::proxy_exception::ProxyException;

use crate::key_access::error::{DetailShape, KeyAccessError};
use crate::key_delegation::error::{DelegationDetail, DelegationError};
use crate::key_patch_fields::error::KeyPatchError;
use crate::key_policy_fields::hooks::HookPolicyError;
use crate::org_admin_keys::OrgAdminKeysError;
use betterlite_server_base::management_guards::error::ManagementGuardError;

// The two shapes an HTTPException detail takes: the string itself, or {"error": message}.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailValue {
    Text(String),
    Error(String),
}

impl DetailValue {
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Text(text) | Self::Error(text) => text,
        }
    }
}

// What a generate route raises and catches: the source's HTTPException, a ProxyException that survives the catch, or a plain exception.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaughtFailure {
    Http {
        status: u16,
        detail: DetailValue,
    },
    Proxy(Box<ProxyException>),
    Failure {
        class: &'static str,
        message: String,
        status: Option<u16>,
        param: Option<String>,
    },
}

impl CaughtFailure {
    #[must_use]
    pub fn http(status: u16, detail: DetailValue) -> Self {
        Self::Http { status, detail }
    }

    #[must_use]
    pub fn text(status: u16, detail: String) -> Self {
        Self::http(status, DetailValue::Text(detail))
    }

    #[must_use]
    pub fn failure(class: &'static str, message: String) -> Self {
        Self::Failure {
            class,
            message,
            status: None,
            param: None,
        }
    }

    // the message LiteLLM's error log line carries, and the one B2400's crash report keys on
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Http { detail, .. } => detail.text().to_owned(),
            Self::Proxy(proxy) => proxy.message.clone(),
            Self::Failure { message, .. } => message.clone(),
        }
    }

    #[must_use]
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            Self::Proxy(proxy) => proxy.code.parse::<u16>().ok(),
            Self::Failure { status, .. } => *status,
        }
    }
}

impl From<OrgAdminKeysError> for CaughtFailure {
    fn from(error: OrgAdminKeysError) -> Self {
        Self::http(
            error.status_code().as_u16(),
            DetailValue::Error(error.detail().error.to_owned()),
        )
    }
}

impl From<KeyPatchError> for CaughtFailure {
    fn from(error: KeyPatchError) -> Self {
        let response = error.response();
        let message = error.to_string();
        match response {
            (Some(status), Some(DetailShape::Text)) => Self::text(status, message),
            (Some(status), Some(DetailShape::Error)) => {
                Self::http(status, DetailValue::Error(message))
            }
            (Some(status), None) => Self::text(status, message),
            (None, None) | (None, Some(DetailShape::Text)) | (None, Some(DetailShape::Error)) => {
                Self::failure("Exception", message)
            }
        }
    }
}

impl From<HookPolicyError> for CaughtFailure {
    fn from(error: HookPolicyError) -> Self {
        match error {
            HookPolicyError::Denied { message } => Self::text(403, message),
            HookPolicyError::NotCoroutine { message } => {
                Self::failure("ValueError", message.to_owned())
            }
            other @ (HookPolicyError::Call(_)
            | HookPolicyError::Decode(_)
            | HookPolicyError::ResultNotAnObject
            | HookPolicyError::DecisionNotBool { .. }
            | HookPolicyError::MessageNotString { .. }) => {
                Self::failure("Exception", other.to_string())
            }
        }
    }
}

impl From<DelegationError> for CaughtFailure {
    fn from(error: DelegationError) -> Self {
        let status = error.status_code().as_u16();
        match error.detail() {
            DelegationDetail::Message(message) => Self::text(status, message),
            DelegationDetail::Error(message) => Self::http(status, DetailValue::Error(message)),
        }
    }
}

impl From<ManagementGuardError> for CaughtFailure {
    fn from(error: ManagementGuardError) -> Self {
        let status = error.status_code().map(|status| status.as_u16());
        let message = error.to_string();
        match status {
            Some(status) => Self::http(status, DetailValue::Error(message)),
            None => Self::failure("Exception", message),
        }
    }
}

impl From<KeyAccessError> for CaughtFailure {
    fn from(error: KeyAccessError) -> Self {
        if let Some(proxy) = error.proxy_exception() {
            return Self::Proxy(Box::new(proxy));
        }
        let response = error.response();
        let message = error.to_string();
        match response {
            (Some(status), Some(DetailShape::Text)) => Self::text(status, message),
            (Some(status), Some(DetailShape::Error)) => {
                Self::http(status, DetailValue::Error(message))
            }
            (Some(status), None) => Self::text(status, message),
            (None, None) | (None, Some(DetailShape::Text)) | (None, Some(DetailShape::Error)) => {
                Self::failure("Exception", message)
            }
        }
    }
}

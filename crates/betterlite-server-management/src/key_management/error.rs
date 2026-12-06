use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::key_access::error::{DetailShape, KeyAccessError};
use crate::key_delegation::error::{DelegationDetail, DelegationError};
use crate::key_patch_fields::error::KeyPatchError;
use crate::key_policy_fields::hooks::HookPolicyError;
use crate::org_admin_keys::OrgAdminKeysError;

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
    },
}

impl CaughtFailure {
    // the message LiteLLM's error log line carries, and the one B2400's crash report keys on
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Http { detail, .. } => detail.text().to_owned(),
            Self::Proxy(proxy) => proxy.message.clone(),
            Self::Failure { message, .. } => message.clone(),
        }
    }
}

// KeyPatchError and KeyAccessError both classify their response shape the same way; KeyAccessError adds a ProxyException that survives the catch.
fn key_response_failure(
    proxy: Option<ProxyException>,
    response: (Option<u16>, Option<DetailShape>),
    message: String,
) -> CaughtFailure {
    if let Some(proxy) = proxy {
        return CaughtFailure::Proxy(Box::new(proxy));
    }
    match response {
        (Some(status), Some(DetailShape::Error)) => CaughtFailure::Http {
            status,
            detail: DetailValue::Error(message),
        },
        (Some(status), _) => CaughtFailure::Http {
            status,
            detail: DetailValue::Text(message),
        },
        (None, _) => CaughtFailure::Failure {
            class: "Exception",
            message,
        },
    }
}

impl From<OrgAdminKeysError> for CaughtFailure {
    fn from(error: OrgAdminKeysError) -> Self {
        CaughtFailure::Http {
            status: error.status_code().as_u16(),
            detail: DetailValue::Error(error.detail().error.to_owned()),
        }
    }
}

impl From<KeyPatchError> for CaughtFailure {
    fn from(error: KeyPatchError) -> Self {
        let response = error.response();
        let message = error.to_string();
        key_response_failure(None, response, message)
    }
}

impl From<HookPolicyError> for CaughtFailure {
    fn from(error: HookPolicyError) -> Self {
        match error {
            HookPolicyError::Denied { message } => CaughtFailure::Http {
                status: 403,
                detail: DetailValue::Text(message),
            },
            HookPolicyError::NotCoroutine { message } => CaughtFailure::Failure {
                class: "ValueError",
                message: message.to_owned(),
            },
            other @ (HookPolicyError::Call(_)
            | HookPolicyError::Decode(_)
            | HookPolicyError::ResultNotAnObject
            | HookPolicyError::DecisionNotBool { .. }
            | HookPolicyError::MessageNotString { .. }) => CaughtFailure::Failure {
                class: "Exception",
                message: other.to_string(),
            },
        }
    }
}

impl From<DelegationError> for CaughtFailure {
    fn from(error: DelegationError) -> Self {
        let status = error.status_code().as_u16();
        let detail = match error.detail() {
            DelegationDetail::Message(message) => DetailValue::Text(message),
            DelegationDetail::Error(message) => DetailValue::Error(message),
        };
        CaughtFailure::Http { status, detail }
    }
}

impl From<ManagementGuardError> for CaughtFailure {
    fn from(error: ManagementGuardError) -> Self {
        let message = error.to_string();
        if let Some(status) = error.status_code() {
            return CaughtFailure::Http {
                status: status.as_u16(),
                detail: DetailValue::Error(message),
            };
        }
        CaughtFailure::Failure {
            class: "Exception",
            message,
        }
    }
}

impl From<KeyAccessError> for CaughtFailure {
    fn from(error: KeyAccessError) -> Self {
        key_response_failure(error.proxy_exception(), error.response(), error.to_string())
    }
}

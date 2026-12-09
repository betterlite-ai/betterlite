use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::error::RealtimeFailure;

const GENERIC_DEFAULT_STATUS: u16 = 500;

// The handler's except block over what a hook raised: an HTTPException carries no message, so str() is "<status>: <detail>".
pub(crate) fn hook_failure(error: &ProxyHookError) -> RealtimeFailure {
    match error {
        ProxyHookError::Http { status, detail } => RealtimeFailure {
            message: format!("{status}: {detail}"),
            error_type: None,
            param: None,
            status: Some(*status),
        },
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => RealtimeFailure {
            message: message.clone(),
            error_type: None,
            param: None,
            status: Some(*status),
        },
        ProxyHookError::Proxy(exception) => RealtimeFailure {
            message: exception.message.clone(),
            error_type: Some(exception.error_type.clone()),
            param: exception.param.clone(),
            status: Some(code_status(&exception.code)),
        },
        ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_) => RealtimeFailure {
            message: error.to_string(),
            error_type: None,
            param: None,
            status: None,
        },
    }
}

// error_status_code: a ProxyException's stringified decimal code, else the generic branch's default.
fn code_status(code: &str) -> u16 {
    if !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit()) {
        code.parse().unwrap_or(GENERIC_DEFAULT_STATUS)
    } else {
        GENERIC_DEFAULT_STATUS
    }
}

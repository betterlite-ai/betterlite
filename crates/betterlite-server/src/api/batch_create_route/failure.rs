use std::fmt::Display;

use betterlite_core::api::batch_create_route::error::BatchCreateRouteError;
use betterlite_core::api::batch_route_support::error::BatchRouteSupportError;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_credentials::routing::AuthorizedCredentialsError;
use betterlite_core::api::file_upload_options::error::FileUploadOptionsError;
use betterlite_core::api::model_credentials::CredentialLookupError;
use betterlite_error::proxy_exception::ProxyException;

use super::provider::RouterCreateError;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::steps::CallStepError;
use crate::pre_call::failure::PreCallFailure;

// an exception create_batch raises other than an HTTPException: a 500 unless it carries its own status
pub(in crate::api) fn raised(error: &dyn Display, status: Option<u16>) -> TuningError {
    TuningError::Raised {
        class: "Exception",
        message: error.to_string(),
        status,
    }
}

// the pre-call stage's raises: a ProxyException as it is, the limiter's ProxyRateLimitError and any other HTTPException by its detail
pub(in crate::api) fn pre_call_error(failure: PreCallFailure) -> TuningError {
    match failure {
        PreCallFailure::Proxy(exception) => TuningError::Proxy(exception),
        PreCallFailure::RateLimited(limited) => TuningError::Http {
            status: 429,
            detail: limited.message,
        },
        PreCallFailure::Http { status, detail } => TuningError::Http {
            status,
            detail: detail
                .as_str()
                .map_or_else(|| detail.to_string(), str::to_owned),
        },
    }
}

// raise_if_required_body_param_missing's ProxyMissingRequiredParamError
pub(super) fn missing_param(error: &CallStepError) -> TuningError {
    let mut exception = batch_error(400, &error.to_string());
    exception.param = error.param().map(str::to_owned);
    TuningError::Proxy(Box::new(exception))
}

// an HTTPException whose detail is {"error": text}, kept as the message str() prints
pub(in crate::api) fn detail_error(status: u16, text: &dyn Display) -> TuningError {
    TuningError::Http {
        status,
        detail: format!("{{'error': '{text}'}}"),
    }
}

// the route's own raises: its HTTPExceptions by their detail, its Python errors as raised
pub(super) fn route_error(error: &BatchCreateRouteError) -> TuningError {
    if error.is_detail() {
        return detail_error(error.status(), error);
    }
    raised(error, Some(error.status()))
}

// validate_managed_id_requirement's HTTPException carries its message as the detail
pub(in crate::api) fn managed_error(error: &FileUploadOptionsError) -> TuningError {
    TuningError::Http {
        status: error.status(),
        detail: error.to_string(),
    }
}

// get_authorized_credentials_for_model: the grant's 403 as raised, the lookup's HTTPException by its {"error": ...} detail
pub(super) fn credentials_error(
    error: AuthorizedCredentialsError<ProxyException, ProxyException>,
) -> TuningError {
    let lookup = match error {
        AuthorizedCredentialsError::Unauthorized(exception) => {
            return TuningError::Proxy(Box::new(exception));
        }
        AuthorizedCredentialsError::Credentials(found) => found,
    };
    match lookup {
        CredentialLookupError::Source { source, .. } => TuningError::Proxy(Box::new(source)),
        CredentialLookupError::RouterMissing | CredentialLookupError::ModelNotFound(_) => {
            let text = lookup.detail_error().unwrap_or_default();
            detail_error(lookup.status().unwrap_or(500), &text)
        }
    }
}

// Router.acreate_batch's raises: the exception it raised with its status, or the route's own 500
pub(super) fn router_error(error: &RouterCreateError) -> TuningError {
    if matches!(error, RouterCreateError::Missing) {
        return detail_error(500, error);
    }
    raised(error, error.status())
}

// B1112's raises: its ProxyException as it is, the router's exception with the status it carries
pub(super) fn support_error(error: BatchRouteSupportError<RouterCreateError>) -> TuningError {
    if let BatchRouteSupportError::Proxy(exception) = error {
        return TuningError::Proxy(exception);
    }
    match &error {
        BatchRouteSupportError::Provider { source, .. } => router_error(source),
        BatchRouteSupportError::Limits(limit) => raised(limit, Some(limit.fields().status)),
        BatchRouteSupportError::Proxy(_)
        | BatchRouteSupportError::Metadata(_)
        | BatchRouteSupportError::ProviderDeadline { .. }
        | BatchRouteSupportError::Encode { .. } => raised(&error, None),
    }
}

// post_call_success_hook's raises: a ProxyException or HTTPException as raised, a provider exception with its status_code, anything else a 500
pub(super) fn hook_error(error: ProxyHookError) -> TuningError {
    let (status, detail) = match error {
        ProxyHookError::Proxy(exception) => return TuningError::Proxy(exception),
        ProxyHookError::Http { status, detail } => (status, detail),
        ProxyHookError::GuardrailRaised {
            status, message, ..
        } => (status, message),
        ProxyHookError::Provider { status, message } => return raised(&message, Some(status)),
        other @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_)) => return raised(&other, None),
    };
    TuningError::Http { status, detail }
}

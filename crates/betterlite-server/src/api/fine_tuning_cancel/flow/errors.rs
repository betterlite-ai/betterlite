use betterlite_config::api::fine_tuning_provider_config::FineTuningConfigError;

use super::ports::CancelError;

const ROUTER_MISSING: &str = "LLM Router not initialized. Ensure models added to proxy.";
const INVALID_REQUEST: &str =
    "Invalid request, No litellm managed file id or custom_llm_provider provided.";
const NONE_HIDDEN: &str = "'NoneType' object has no attribute '_hidden_params'";
const ATTRIBUTE_ERROR: &str = "AttributeError";
const VALUE_ERROR: &str = "ValueError";

pub(super) fn router_missing() -> CancelError {
    CancelError::Http {
        status: 500_u16,
        detail: format!("{{'error': '{ROUTER_MISSING}'}}"),
    }
}

pub(super) fn invalid_request() -> CancelError {
    CancelError::Http {
        status: 400_u16,
        detail: String::from(INVALID_REQUEST),
    }
}

pub(super) fn attribute_error(kind: &str) -> CancelError {
    CancelError::Raised {
        class: ATTRIBUTE_ERROR,
        message: format!("'{kind}' object has no attribute 'get'"),
        status: None,
    }
}

pub(super) fn none_hidden_error() -> CancelError {
    CancelError::Raised {
        class: ATTRIBUTE_ERROR,
        message: String::from(NONE_HIDDEN),
        status: None,
    }
}

// the exception get_fine_tuning_provider_config raises: ValueError for an unreadable list, AttributeError for an entry .get cannot read
pub(super) fn config_error(error: &FineTuningConfigError) -> CancelError {
    let class = match error {
        FineTuningConfigError::Unset
        | FineTuningConfigError::NotAList
        | FineTuningConfigError::Environment(_) => VALUE_ERROR,
        FineTuningConfigError::NotAProviderMap { .. } => ATTRIBUTE_ERROR,
    };
    CancelError::Raised {
        class,
        message: error.to_string(),
        status: None,
    }
}

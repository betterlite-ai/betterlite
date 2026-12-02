use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::errors::ProxyHookError;

const INTERNAL_SERVER_ERROR: &str = "internal_server_error";
const MALFORMED_RETURN: &str = "async_filter_listed_models must return a sequence of model names";

// LiteLLM's ProxyLogging.hidden_by_listing_callbacks
pub async fn hidden_by_listing_callbacks(
    user_api_key_dict: &UserAPIKeyAuth,
    model_names: &[String],
    capabilities: &CallbackCapabilities,
) -> Result<BTreeSet<String>, ProxyHookError> {
    let filters = &capabilities.listed_models_filters;
    if filters.is_empty() {
        return Ok(BTreeSet::new());
    }
    let candidates = model_names.to_vec();
    let mut kept = candidates.clone();
    for filter in filters {
        if kept.is_empty() {
            break;
        }
        let returned = filter
            .filter_listed_models(user_api_key_dict, kept.clone())
            .await
            .map_err(|_error| malformed_filter_return(filter.class_name()))?;
        let allowed: BTreeSet<String> = returned.into_iter().collect();
        kept.retain(|name| allowed.contains(name));
    }
    Ok(candidates
        .into_iter()
        .filter(|name| !kept.contains(name))
        .collect())
}

// _raise_malformed_listing_filter_return; a typed filter can only fail by erroring
fn malformed_filter_return(class_name: &str) -> ProxyHookError {
    ProxyHookError::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: format!("{class_name}.{MALFORMED_RETURN}"),
        error_type: INTERNAL_SERVER_ERROR.to_owned(),
        param: None,
        code: ExceptionCode::Status(500),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })))
}

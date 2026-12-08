use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::{CredentialEntry, CredentialSnapshot};
use betterlite_config::sections::request_model_overrides::Settings as ModelOverridesSettings;
use betterlite_config::sections::request_setup::Settings as ForwardedForSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_intake::error::RequestIntakeError;
use betterlite_core::api::request_intake::settings::{IntakeFlag, IntakeSettings};
use betterlite_core::api::request_model_overrides::RequestModelOverridesService;
use betterlite_core::api::request_setup::error::RequestSetupError;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::{ErrorCode, HelperError};
use betterlite_policy::registry::{PolicyRegistry, RegistryError};
use indexmap::IndexMap;

use super::Call;

const FORWARD_KEY: &str = "forward_llm_provider_auth_headers";
const OVERWRITE_KEY: &str = "overwrite_user_with_key_hash";
const TURN_OFF_KEY: &str = "turn_off_message_logging";
const KEY_HEADER_KEY: &str = "litellm_key_header_name";
const PARALLEL_KEY: &str = "global_max_parallel_requests";
const X_FORWARDED_KEY: &str = "use_x_forwarded_for";
const DROP_PARAMS_KEY: &str = "drop_params";
const CREDENTIAL_OVERRIDES_KEY: &str = "enable_model_config_credential_overrides";
const METADATA_FIELD: &str = "metadata";
const GUARDRAILS_KEY: &str = "guardrails";
const APPLIED_POLICIES_KEY: &str = "applied_policies";

// the callable reads general_settings for truthiness first and the litellm module attribute second
pub(super) fn intake_settings(call: &Call) -> IntakeSettings {
    let general = call.general_settings.as_ref();
    let supplied = general.is_some();
    let general_forward = general.is_some_and(|settings| {
        !settings.is_empty() && settings.get(FORWARD_KEY).is_some_and(truthy)
    });
    let module_forward = call.litellm_settings.get(FORWARD_KEY).is_some_and(truthy);
    IntakeSettings {
        forward_provider_auth: IntakeFlag(general_forward || module_forward),
        overwrite_user_with_key_hash: IntakeFlag(
            call.litellm_settings
                .get(OVERWRITE_KEY)
                .is_some_and(|flag| matches!(flag, Json::Bool(true))),
        ),
        turn_off_message_logging: IntakeFlag(
            call.litellm_settings
                .get(TURN_OFF_KEY)
                .is_some_and(|flag| matches!(flag, Json::Bool(true))),
        ),
        use_x_forwarded_for: IntakeFlag(
            general
                .and_then(|settings| settings.get(X_FORWARDED_KEY))
                .is_some_and(|flag| matches!(flag, Json::Bool(true))),
        ),
        general_settings_supplied: IntakeFlag(supplied),
        drop_params_configured: IntakeFlag(call.litellm_settings.contains_key(DROP_PARAMS_KEY)),
        otel_enabled: IntakeFlag(false),
        forward_traceparent: IntakeFlag(false),
        litellm_key_header_name: general
            .and_then(|settings| settings.get(KEY_HEADER_KEY))
            .and_then(text),
        global_max_parallel_requests: general
            .and_then(|settings| settings.get(PARALLEL_KEY))
            .and_then(integer),
        limits: ApiLimits::default(),
    }
}

pub(super) fn forwarded_for(call: &Call) -> ForwardedForSettings {
    ForwardedForSettings {
        use_x_forwarded_for: call
            .general_settings
            .as_ref()
            .and_then(|settings| settings.get(X_FORWARDED_KEY))
            .and_then(|flag| match flag {
                Json::Bool(value) => Some(*value),
                Json::Null | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            }),
    }
}

pub(super) fn overrides(call: &Call) -> RequestModelOverridesService {
    RequestModelOverridesService::new(
        ModelOverridesSettings {
            credential_overrides: call
                .litellm_settings
                .get(CREDENTIAL_OVERRIDES_KEY)
                .is_some_and(|flag| matches!(flag, Json::Bool(true))),
            ..ModelOverridesSettings::default()
        },
        None,
        Arc::new(credentials(call)),
    )
}

fn credentials(call: &Call) -> CredentialSnapshot {
    CredentialSnapshot::new(
        call.credentials
            .iter()
            .map(|item| CredentialEntry {
                credential_name: item.credential_name.clone(),
                credential_values: item.credential_values.clone(),
            })
            .collect(),
    )
}

// load_policies({}) initializes an empty registry on both sides, so every call resolves the same way
pub(super) fn policies(call: &Call) -> Result<PolicyRegistry, Box<HelperError>> {
    let mut registry = PolicyRegistry::default();
    registry
        .load_policies(call.policies.clone())
        .map_err(|error| registry_error(&error))?;
    Ok(registry)
}

// LiteLLM builds these two lists from Python sets, so their order follows the process hash seed; sorting
// both answers compares membership, while the behavior tests pin the order betterlite produces
pub(super) fn normalized(mut data: RequestData) -> RequestData {
    if let Some(Json::Object(bucket)) = data.get_mut(METADATA_FIELD) {
        for key in [GUARDRAILS_KEY, APPLIED_POLICIES_KEY] {
            sort_text_list(bucket, key);
        }
    }
    data
}

fn sort_text_list(bucket: &mut IndexMap<String, Json>, key: &str) {
    let Some(Json::List(items)) = bucket.get_mut(key) else {
        return;
    };
    if !items.iter().all(|item| matches!(item, Json::Text(_))) {
        return;
    }
    let mut names: Vec<String> = items
        .iter()
        .filter_map(text_of)
        .map(str::to_owned)
        .collect();
    names.sort_unstable();
    *items = names.into_iter().map(Json::Text).collect();
}

fn text_of(value: &Json) -> Option<&str> {
    match value {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn truthy(value: &Json) -> bool {
    match value {
        Json::Null => false,
        Json::Bool(flag) => *flag,
        Json::Number(number) => number.as_i64().is_none_or(|amount| amount != 0),
        Json::Text(text) => !text.is_empty(),
        Json::List(items) => !items.is_empty(),
        Json::Object(map) => !map.is_empty(),
    }
}

fn text(value: &Json) -> Option<String> {
    match value {
        Json::Text(text) => Some(text.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn integer(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn registry_error(error: &RegistryError) -> Box<HelperError> {
    Box::new(HelperError {
        class: "ValueError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

pub(super) fn intake_error(error: &RequestIntakeError) -> Box<HelperError> {
    let facts = error.facts();
    Box::new(HelperError {
        class: "RequestIntakeError".to_owned(),
        status: Some(facts.status),
        error_type: Some(Some(facts.error_type.to_owned())),
        param: Some(facts.param),
        code: Some(Some(ErrorCode::Text(facts.code.to_owned()))),
        message: error.to_string(),
    })
}

pub(super) fn setup_error(error: &RequestSetupError) -> Box<HelperError> {
    let facts = error.facts();
    Box::new(HelperError {
        class: "RequestSetupError".to_owned(),
        status: Some(facts.status),
        error_type: Some(Some(facts.error_type.to_owned())),
        param: Some(facts.param),
        code: Some(Some(ErrorCode::Text(facts.code.to_owned()))),
        message: error.to_string(),
    })
}

pub(super) mod aim;
pub(super) mod aporia;
pub(super) mod cato;
pub(super) mod dynamoai;
pub(super) mod enkryptai;
pub(super) mod javelin;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_config::loader::EnvironmentLookup as _;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::mpsc::{Receiver, Sender};

use super::vendor_hook::SharedEnvironment;

pub(super) use super::detect_vendors::{
    MOD, POST, PRE, STREAM, STREAM_CAPACITY, hook_identity, hook_moderation, hook_post_success,
    hook_pre_call, hook_streaming_iterator, overrides, response_object, stream_value,
};
pub(super) use super::live::LiveGuardrail;
pub(super) use super::ports::ClassPorts;
pub(super) use super::scan_vendors::convert;
pub(super) use super::stream::VendorStream;
pub(super) use super::vendor_hook::{HookFuture, VendorHook};
pub(super) use crate::guardrails::callback_caps::traits::HookOverrides;
pub(super) use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
pub(super) use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
pub(super) use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks::{
    self, DuringCall, PostCall, PreCall,
};
pub(super) use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
pub(super) use betterlite_guardrails::guardrail_base::GuardrailBase;
pub(super) use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
pub(super) use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
pub(super) use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
pub(super) use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
pub(super) use betterlite_guardrails::guardrail_registry::classes::prompt_vendor_error::PromptVendorError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
pub(super) use betterlite_guardrails::tool_permission_requests::header_mutation::record_applied_guardrail;

pub(super) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);

pub(super) fn optional_duration(
    seconds: Option<f64>,
    field: &'static str,
) -> Result<Option<Duration>, PromptVendorError> {
    match seconds {
        Some(value) => Duration::try_from_secs_f64(value)
            .map(Some)
            .map_err(|source| PromptVendorError::Timeout(field, source)),
        None => Ok(None),
    }
}

pub(super) fn should_run(
    base: &GuardrailBase,
    data: &Object,
    event: GuardrailEventHooks,
) -> Result<bool, GuardrailFailure> {
    base.should_run_guardrail(data, event, &BTreeSet::new())
        .map_err(GuardrailFailure::from)
}

pub(super) fn shared_environment(ports: &ClassPorts) -> SharedEnvironment {
    SharedEnvironment(Arc::clone(&ports.environment))
}

pub(super) fn qualified_api_key(
    environment: &SharedEnvironment,
    explicit: Option<&SecretString>,
    vendor: &'static str,
    variable: &'static str,
) -> Result<SecretString, PromptVendorError> {
    match explicit.filter(|key| !key.expose_secret().is_empty()) {
        Some(key) => Ok(key.clone()),
        None => environment
            .lookup(variable)
            .filter(|key| !key.is_empty())
            .map(SecretString::from)
            .ok_or(PromptVendorError::MissingApiKey { vendor, variable }),
    }
}

pub(super) fn api_base_or_default(
    environment: &SharedEnvironment,
    explicit: Option<&str>,
    variable: &str,
    default: &str,
) -> String {
    explicit
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            environment
                .lookup(variable)
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| default.to_owned())
}

pub(super) fn key_alias_of(key: &UserAPIKeyAuth) -> Option<String> {
    SessionRecord::from_auth(key).key_alias
}

pub(super) async fn forward_raw(mut input: Receiver<StreamItem>, output: Sender<StreamItem>) {
    while let Some(item) = input.recv().await {
        if output.send(item).await.is_err() {
            break;
        }
    }
}

pub(super) async fn forward_items(output: &Sender<StreamItem>, items: Vec<StreamItem>) {
    for item in items {
        if output.send(item).await.is_err() {
            break;
        }
    }
}

pub(super) fn key_text(key: &UserApiKey, field: &str) -> Option<String> {
    match key.get(field) {
        Some(GuardrailValue::Text(text)) if !text.is_empty() => Some(text.clone()),
        None | Some(_) => None,
    }
}

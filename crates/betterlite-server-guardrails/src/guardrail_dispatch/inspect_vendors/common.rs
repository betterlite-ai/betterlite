pub(super) use super::super::apply_vendors::APPLY_ONLY;
pub(super) use super::super::live::LiveGuardrail;
pub(super) use super::super::ports::ClassPorts;
pub(super) use super::super::stream::VendorStream;
pub(super) use super::super::vendor_hook::{HookFuture, VendorHook};
pub(super) use crate::guardrails::callback_caps::traits::HookOverrides;
pub(super) use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
pub(super) use betterlite_config::loader::EnvironmentLookup;
pub(super) use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
pub(super) use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
pub(super) use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
pub(super) use betterlite_guardrails::guardrail_base::GuardrailBase;
pub(super) use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
pub(super) use betterlite_guardrails::guardrail_base::inputs::{
    GuardrailApiInputs, GuardrailLogTarget,
};
pub(super) use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
pub(super) use betterlite_guardrails::guardrail_message_scope::{Object, StreamItem};
pub(super) use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
pub(super) use betterlite_guardrails::guardrail_registry::classes::inspect_vendor_error::InspectVendorError;
pub(super) use indexmap::IndexMap;
pub(super) use serde::Serialize;
pub(super) use serde::de::DeserializeOwned;
pub(super) use std::collections::{BTreeMap, BTreeSet};
pub(super) use tokio::sync::mpsc::{Receiver, Sender};
pub(super) const APPLY: u8 = 1_u8;
pub(super) const PRE: u8 = 2_u8;
pub(super) const MOD: u8 = 4_u8;
pub(super) const POST: u8 = 8_u8;
pub(super) const STREAM: u8 = 16_u8;
pub(super) const fn overrides(flags: u8) -> HookOverrides {
    let mut overrides = APPLY_ONLY;
    overrides.apply_guardrail = flags & APPLY != 0;
    overrides.request.pre_call = flags & PRE != 0;
    overrides.request.moderation = flags & MOD != 0;
    overrides.post_call.success = flags & POST != 0;
    overrides.streaming.iterator = flags & STREAM != 0;
    overrides
}
macro_rules! hook_identity {
    ($class:expr, $flags:expr) => {
        fn class_name(&self) -> &'static str {
            $class
        }
        fn overrides(&self) -> super::common::HookOverrides {
            super::common::overrides($flags)
        }
    };
}
macro_rules! hook_pre_call {
    ($this:ident, $key:ident, $data:ident, $call_type:ident, $body:block) => {
        fn pre_call<'call>(
            &'call self,
            $key: &'call UserAPIKeyAuth,
            $data: &'call mut Object,
            $call_type: &'call str,
        ) -> HookFuture<'call, PreCallOutcome> {
            let $this = self;
            Box::pin(async move { ($body).map(|()| PreCallOutcome::Data($data.clone())) })
        }
    };
}
macro_rules! hook_moderation {
    ($this:ident, $key:ident, $data:ident, $call_type:ident, $body:block) => {
        fn moderation<'call>(
            &'call self,
            $key: Option<&'call UserAPIKeyAuth>,
            $data: &'call mut Object,
            $call_type: &'call str,
        ) -> HookFuture<'call, ()> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_post_success {
    ($this:ident, $key:ident, $data:ident, $response:ident, $body:block) => {
        fn post_call_success<'call>(
            &'call self,
            $key: Option<&'call UserAPIKeyAuth>,
            $data: &'call mut Object,
            $response: &'call mut GuardrailValue,
        ) -> HookFuture<'call, Option<GuardrailValue>> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_streaming_iterator {
    ($this:ident, $stream:ident, $body:block) => {
        fn streaming_iterator<'call>(
            &'call self,
            $stream: VendorStream<'call>,
        ) -> HookFuture<'call, Option<VendorStream<'call>>> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_apply_guardrail {
    ($this:ident, $inputs:ident, $data:ident, $input_type:ident, $log:ident, $body:block) => {
        fn apply_guardrail<'call>(
            &'call self,
            $inputs: GuardrailApiInputs,
            $data: &'call mut Object,
            $input_type: GuardrailInputType,
            $log: Option<&'call mut GuardrailLogTarget>,
        ) -> HookFuture<'call, GuardrailApiInputs> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
macro_rules! hook_logging {
    ($this:ident, $kwargs:ident, $result:ident, $call_type:ident, $body:block) => {
        fn logging_hook<'call>(
            &'call self,
            $kwargs: &'call mut Object,
            $result: &'call mut GuardrailValue,
            $call_type: &'call str,
        ) -> HookFuture<'call, ()> {
            let $this = self;
            Box::pin(async move $body)
        }
    };
}
pub(super) use {
    hook_apply_guardrail, hook_identity, hook_logging, hook_moderation, hook_post_success,
    hook_pre_call, hook_streaming_iterator,
};
pub(super) fn setting(
    value: Option<&str>,
    environment: &dyn EnvironmentLookup,
    variable: &str,
) -> Option<String> {
    let configured = value.filter(|text| !text.is_empty()).map(str::to_owned);
    configured.or_else(|| environment.lookup(variable).filter(|text| !text.is_empty()))
}
pub(super) fn convert_json<T: DeserializeOwned, V: Serialize>(
    value: &V,
) -> Result<T, GuardrailFailure> {
    serde_json::from_str(&encode_json(value)?).map_err(|source| json_failure(&source))
}
pub(super) fn detail_map<T: Serialize>(
    payload: &T,
) -> Result<IndexMap<String, GuardrailValue>, GuardrailFailure> {
    serde_json::from_str(&encode_json(payload)?).map_err(|source| json_failure(&source))
}
fn encode_json<T: Serialize>(value: &T) -> Result<String, GuardrailFailure> {
    serde_json::to_string(value).map_err(|source| json_failure(&source))
}
fn json_failure(source: &serde_json::Error) -> GuardrailFailure {
    GuardrailFailure::Other(format!("guardrail JSON conversion failed: {source}"))
}
pub(super) fn has_bytes(items: &[StreamItem]) -> bool {
    items
        .iter()
        .any(|item| matches!(item, StreamItem::Bytes(_)))
}
pub(super) fn log_field(
    data: &Object,
    log: Option<&GuardrailLogTarget>,
    keys: &[&str],
) -> Option<String> {
    let params = log.and_then(|target| target.litellm_params.as_ref());
    let detail = log.and_then(|target| target.model_call_params.as_ref());
    for key in keys {
        for fields in [Some(data), params, detail] {
            if let Some(value) = fields.and_then(|map| map.get(*key)).and_then(text_value) {
                return Some(value.to_owned());
            }
        }
    }
    None
}
pub(super) fn text_value(value: &GuardrailValue) -> Option<&str> {
    let GuardrailValue::Text(text) = value else {
        return None;
    };
    Some(text)
}
pub(super) fn object_value(value: &GuardrailValue) -> Option<&BTreeMap<String, GuardrailValue>> {
    let GuardrailValue::Object(fields) = value else {
        return None;
    };
    Some(fields)
}
pub(super) async fn drain(input: &mut Receiver<StreamItem>) -> Vec<StreamItem> {
    let mut items = Vec::new();
    while let Some(item) = input.recv().await {
        items.push(item);
    }
    items
}
pub(super) async fn forward(output: &Sender<StreamItem>, items: Vec<StreamItem>) {
    for item in items {
        if output.send(item).await.is_err() {
            break;
        }
    }
}

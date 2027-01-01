pub mod contract_hook;
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_logging::callback_logger::CallbackLogger;
use futures_util::future::BoxFuture;

use super::stream::VendorStream;
use crate::guardrails::callback_caps::traits::HookOverrides;

pub type HookFuture<'call, T> = BoxFuture<'call, Result<T, GuardrailFailure>>;

// Boxed futures keep the trait object safe, since GuardrailContract answers with impl Future
pub trait VendorHook: Send + Sync {
    fn class_name(&self) -> &'static str;

    // the hooks the vendor's LiteLLM class defines on itself, which proxy/utils.py finds by walking the class dictionaries
    fn overrides(&self) -> HookOverrides;

    fn should_run_guardrail(
        &self,
        base: &GuardrailBase,
        data: &Object,
        event: GuardrailEventHooks,
    ) -> Result<bool, GuardrailSelectionError> {
        base.should_run_guardrail(data, event, &BTreeSet::new())
    }

    fn messages_cover_full_request(&self) -> bool {
        false
    }

    // a v1 class's own moderation_check attribute, which during_call_hook reads only when no event_hook is set
    fn moderation_check(&self) -> Option<&'static str> {
        None
    }

    fn streaming_attributes(&self) -> BTreeMap<String, GuardrailValue> {
        BTreeMap::new()
    }

    fn pre_call<'call>(
        &'call self,
        _: &'call UserAPIKeyAuth,
        _: &'call mut Object,
        _: &'call str,
    ) -> HookFuture<'call, PreCallOutcome> {
        Box::pin(async { Ok(PreCallOutcome::Unchanged) })
    }

    fn moderation<'call>(
        &'call self,
        _key: Option<&'call UserAPIKeyAuth>,
        _data: &'call mut Object,
        _call_type: &'call str,
    ) -> HookFuture<'call, ()> {
        Box::pin(async { Ok(()) })
    }

    fn post_call_success<'call>(
        &'call self,
        _key: Option<&'call UserAPIKeyAuth>,
        _data: &'call mut Object,
        _response: &'call mut GuardrailValue,
    ) -> HookFuture<'call, Option<GuardrailValue>> {
        Box::pin(async { Ok(None) })
    }

    fn streaming_chunk<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        _response: &'call str,
    ) -> HookFuture<'call, Option<String>> {
        Box::pin(async { Ok(None) })
    }

    fn streaming_iterator<'call>(
        &'call self,
        stream: VendorStream<'call>,
    ) -> HookFuture<'call, Option<VendorStream<'call>>> {
        Box::pin(async move { Ok(Some(stream)) })
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        _data: &'call mut Object,
        _input_type: GuardrailInputType,
        _log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(async move { Ok(inputs) })
    }

    fn logging_hook<'call>(
        &'call self,
        _kwargs: &'call mut Object,
        _result: &'call mut GuardrailValue,
        _call_type: &'call str,
    ) -> HookFuture<'call, ()> {
        Box::pin(async { Ok(()) })
    }

    // a class that defines its own async_logging_hook; every other apply_guardrail class runs CustomGuardrail's logging_only scan
    fn own_logging_hook(&self) -> bool {
        false
    }

    // the CustomLogger the guardrail also is, whose success, failure and MCP tool events the held logger forwards
    fn callback_logger(&self) -> Option<Arc<dyn CallbackLogger>> {
        None
    }
}

// A constructor bound `L: EnvironmentLookup` needs a sized value, so the shared lookup goes in this wrapper
pub struct SharedEnvironment(pub Arc<dyn EnvironmentLookup>);

impl EnvironmentLookup for SharedEnvironment {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0.lookup(name)
    }

    fn system_home(&self) -> Option<PathBuf> {
        self.0.system_home()
    }
}

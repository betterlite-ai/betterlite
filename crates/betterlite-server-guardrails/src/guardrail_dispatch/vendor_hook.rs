mod tests;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use futures_util::future::BoxFuture;

use super::live::LiveGuardrail;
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

    fn pre_call<'call>(
        &'call self,
        _key: &'call UserAPIKeyAuth,
        _data: &'call mut Object,
        _call_type: &'call str,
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
}

pub struct ContractHook<G> {
    pub guard: G,
    pub class_name: &'static str,
    pub overrides: HookOverrides,
}

impl<G: GuardrailContract + Send + Sync> VendorHook for ContractHook<G> {
    fn class_name(&self) -> &'static str {
        self.class_name
    }

    fn overrides(&self) -> HookOverrides {
        self.overrides
    }

    fn messages_cover_full_request(&self) -> bool {
        self.guard.messages_cover_full_request()
    }

    fn apply_guardrail<'call>(
        &'call self,
        inputs: GuardrailApiInputs,
        data: &'call mut Object,
        input_type: GuardrailInputType,
        log: Option<&'call mut GuardrailLogTarget>,
    ) -> HookFuture<'call, GuardrailApiInputs> {
        Box::pin(self.guard.apply_guardrail(inputs, data, input_type, log))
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

impl LiveGuardrail {
    pub async fn streaming_chunk(
        &self,
        key: &UserAPIKeyAuth,
        response: &str,
    ) -> Result<Option<String>, GuardrailFailure> {
        match self {
            Self::Vendor(hook) => hook.streaming_chunk(key, response).await,
            Self::ToolPermission(_)
            | Self::ToolPolicy(_)
            | Self::Compression
            | Self::Presidio(_)
            | Self::SemanticGuard(_)
            | Self::VigilGuard(_)
            | Self::Typesafe(_)
            | Self::Xecguard(_) => Ok(None),
        }
    }

    pub fn should_run_guardrail(
        &self,
        base: &GuardrailBase,
        data: &Object,
        event: GuardrailEventHooks,
    ) -> Result<bool, GuardrailSelectionError> {
        match self {
            Self::Vendor(hook) => hook.should_run_guardrail(base, data, event),
            Self::ToolPermission(_)
            | Self::ToolPolicy(_)
            | Self::Compression
            | Self::Presidio(_)
            | Self::SemanticGuard(_)
            | Self::VigilGuard(_)
            | Self::Typesafe(_)
            | Self::Xecguard(_) => base.should_run_guardrail(data, event, &BTreeSet::new()),
        }
    }
}

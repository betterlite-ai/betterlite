use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::callback::{CallbackSpec, GuardrailCallback};
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::presidio_runtime::PresidioGuard;
use betterlite_guardrails::presidio_streams::assembly::StreamAssembly;
use betterlite_guardrails::semantic_guard_hook::SemanticGuardrail;
use betterlite_guardrails::tool_permission::ToolPermissionGuardrail;
use betterlite_guardrails::tool_permission_requests::pre_call_hook;
use betterlite_guardrails::tool_permission_responses::streaming::streaming_iterator_hook;
use betterlite_guardrails::tool_permission_responses::success_hook::{
    ResponseFormat, post_call_success_hook,
};
use betterlite_guardrails::tool_policy::ToolPolicyGuardrail;
use betterlite_guardrails::typesafe_runtime::TypeSafeGuard;
use betterlite_guardrails::vigil_runtime::VigilGuard;
use betterlite_guardrails::xecguard_runtime::XecGuardGuard;

use super::builtin_kinds;
use super::ports::{CallerToolCalls, ClassPorts};
use super::responses::PresidioStep::{Logging, PostCall};
use super::responses::{presidio_response, xecguard_logging};
use super::semantic::LazyRouter;
use super::stream::{StreamCall, tool_failure};
use super::vendor_hook::VendorHook;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::HookOverrides;

pub enum LiveGuardrail {
    ToolPermission(Box<ToolPermissionGuardrail>),
    ToolPolicy(Box<ToolPolicyGuardrail>),
    Compression,
    Presidio(Box<PresidioGuard>),
    SemanticGuard(Box<(SemanticGuardrail<LazyRouter>, Arc<dyn CallerToolCalls>)>),
    VigilGuard(Box<VigilGuard>),
    Typesafe(Box<TypeSafeGuard>),
    Xecguard(Box<XecGuardGuard>),
    Vendor(Box<dyn VendorHook>),
}

impl LiveGuardrail {
    pub async fn build(
        callback: &GuardrailCallback,
        ports: &ClassPorts,
    ) -> Result<Self, ClassBuildError> {
        match &callback.spec {
            CallbackSpec::ToolPermission(args) => {
                let guard = ToolPermissionGuardrail::new(args.clone())?;
                Ok(Self::ToolPermission(Box::new(guard)))
            }
            CallbackSpec::ToolPolicy(policy) => {
                Ok(Self::ToolPolicy(Box::new(ToolPolicyGuardrail {
                    base: policy.base.clone(),
                    policies: Arc::clone(&policy.policies),
                    names: Arc::clone(&policy.names),
                })))
            }
            CallbackSpec::Compression(_) => Ok(Self::Compression),
            CallbackSpec::Presidio(args) => ports.presidio(args, callback.base.clone()).await,
            CallbackSpec::Hook(spec) => ports.vendor(&spec.kind, &callback.base).await,
            CallbackSpec::Lakera(args) => builtin_kinds::lakera(ports, args, &callback.base),
            CallbackSpec::LakeraV2(args) => builtin_kinds::lakera_v2(ports, args, &callback.base),
            CallbackSpec::Bedrock(args) => builtin_kinds::bedrock(ports, args, &callback.base),
        }
    }

    #[must_use]
    pub fn overrides(&self) -> HookOverrides {
        if let Self::Vendor(hook) = self {
            return hook.overrides();
        }
        let mut hooks = HookOverrides::default();
        let apply_guardrail = matches!(
            self,
            Self::ToolPolicy(_)
                | Self::Presidio(_)
                | Self::Typesafe(_)
                | Self::Xecguard(_)
                | Self::VigilGuard(_)
        );
        hooks.request.pre_call = matches!(
            self,
            Self::ToolPermission(_) | Self::Presidio(_) | Self::SemanticGuard(_)
        );
        hooks.apply_guardrail = apply_guardrail;
        hooks.post_call.success = hooks.request.pre_call;
        hooks.streaming.iterator = matches!(self, Self::ToolPermission(_) | Self::Presidio(_));
        hooks
    }

    pub async fn pre_call(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut Object,
        call_type: &str,
    ) -> Result<PreCallOutcome, GuardrailFailure> {
        match self {
            Self::Vendor(hook) => hook.pre_call(key, data, call_type).await,
            Self::ToolPermission(guard) => {
                pre_call_hook(guard, data, &BTreeSet::new())?;
                Ok(PreCallOutcome::Data(data.clone()))
            }
            Self::Presidio(guard) => {
                guard.pre_call(data, call_type).await?;
                Ok(PreCallOutcome::Data(data.clone()))
            }
            Self::SemanticGuard(guard) => {
                guard
                    .0
                    .async_pre_call_hook(data, call_type, &guard.1.for_key(Some(key)))
                    .await?;
                Ok(PreCallOutcome::Unchanged)
            }
            Self::ToolPolicy(_)
            | Self::Compression
            | Self::VigilGuard(_)
            | Self::Typesafe(_)
            | Self::Xecguard(_) => Ok(PreCallOutcome::Unchanged),
        }
    }

    pub async fn logging_hook(
        &self,
        kwargs: &mut Object,
        result: &mut GuardrailValue,
        call_type: &str,
    ) -> Result<(), GuardrailFailure> {
        match self {
            Self::Vendor(hook) => hook.logging_hook(kwargs, result, call_type).await,
            Self::Presidio(guard) => {
                presidio_response(guard, kwargs, result, Logging { call_type }).await
            }
            Self::Xecguard(guard) => xecguard_logging(guard, kwargs, result).await,
            Self::ToolPermission(_)
            | Self::ToolPolicy(_)
            | Self::Compression
            | Self::SemanticGuard(_)
            | Self::VigilGuard(_)
            | Self::Typesafe(_) => Ok(()),
        }
    }

    pub async fn post_call_success(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut Object,
        response: Option<&mut GuardrailValue>,
    ) -> Result<Option<GuardrailValue>, GuardrailFailure> {
        let Some(body) = response else {
            return Ok(None);
        };
        match self {
            Self::Vendor(hook) => return hook.post_call_success(key, data, &mut *body).await,
            Self::ToolPermission(guard) => {
                let chat = matches!(&*body, GuardrailValue::Object(fields) if fields.contains_key("choices"));
                let format = if chat {
                    ResponseFormat::OpenAi
                } else {
                    ResponseFormat::Anthropic
                };
                post_call_success_hook(guard, data, format, &BTreeSet::new(), &mut *body)?;
            }
            Self::Presidio(guard) => presidio_response(guard, data, &mut *body, PostCall).await?,
            Self::SemanticGuard(guard) => {
                return Ok(Some(
                    guard
                        .0
                        .async_post_call_success_hook(data, body.clone())
                        .await?,
                ));
            }
            Self::ToolPolicy(_)
            | Self::Compression
            | Self::VigilGuard(_)
            | Self::Typesafe(_)
            | Self::Xecguard(_) => return Ok(None),
        }
        Ok(Some(body.clone()))
    }

    pub async fn streaming_iterator<'call, A>(
        &'call self,
        stream: StreamCall<'call, A>,
    ) -> Result<Option<StreamCall<'call, A>>, GuardrailFailure>
    where
        A: StreamAssembly,
    {
        match (self, stream) {
            (Self::Vendor(hook), StreamCall::Vendor(vendor)) => {
                let handed = hook.streaming_iterator(vendor).await?;
                return Ok(handed.map(StreamCall::Vendor));
            }
            (Self::ToolPermission(guard), StreamCall::ToolPermission(tool)) => {
                streaming_iterator_hook(guard, tool.limits, tool.services, tool.input, tool.output)
                    .await
                    .map_err(tool_failure)?;
            }
            (Self::Presidio(guard), StreamCall::Presidio(mut pii)) => {
                guard
                    .streaming_iterator(pii.data, pii.assembly, &mut pii.input, &pii.output)
                    .await?;
            }
            (Self::ToolPermission(_), StreamCall::Presidio(_) | StreamCall::Vendor(_))
            | (Self::Presidio(_), StreamCall::ToolPermission(_) | StreamCall::Vendor(_))
            | (Self::Vendor(_), StreamCall::ToolPermission(_) | StreamCall::Presidio(_)) => {
                return Err(GuardrailFailure::Other(
                    "incompatible guardrail stream".to_owned(),
                ));
            }
            (
                Self::ToolPolicy(_)
                | Self::Compression
                | Self::SemanticGuard(_)
                | Self::Typesafe(_)
                | Self::Xecguard(_)
                | Self::VigilGuard(_),
                original,
            ) => return Ok(Some(original)),
        }
        Ok(None)
    }

    pub async fn moderation(
        &self,
        key: Option<&UserAPIKeyAuth>,
        data: &mut Object,
        call_type: &str,
    ) -> Result<(), GuardrailFailure> {
        // none of B8666's classes overrides async_moderation_hook, so only a vendor answers
        if let Self::Vendor(hook) = self {
            return hook.moderation(key, data, call_type).await;
        }
        Ok(())
    }

    pub async fn streaming_chunk(
        &self,
        key: &UserAPIKeyAuth,
        response: &str,
    ) -> Result<Option<String>, GuardrailFailure> {
        // no built class overrides async_post_call_streaming_hook, so only a vendor answers
        let Self::Vendor(hook) = self else {
            return Ok(None);
        };
        hook.streaming_chunk(key, response).await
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

    // ast-grep-ignore: no-one-line-functions - the task names this CustomGuardrail default hook and no built class overrides it
    pub const fn post_call_failure(
        &self,
        _data: &mut Object,
        _original_exception: &ProxyHookError,
        _traceback: Option<&str>,
    ) -> Option<HttpException> {
        None
    }
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names this CustomGuardrail default hook and no built class overrides it
    pub const fn response_headers(
        &self,
        _data: &Object,
        _response: &GuardrailValue,
    ) -> BTreeMap<String, String> {
        BTreeMap::new()
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::{presidio_runtime, xecguard_runtime};
use betterlite_config::tls::TlsPolicy;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_records::record::GuardrailSpanSink;
use betterlite_guardrails::guardrail_registry::callback::{CallbackSpec, GuardrailCallback};
use betterlite_guardrails::hook_initializers::secret_lookup::SecretLookup;
use betterlite_guardrails::presidio_runtime::PresidioGuard;
use betterlite_guardrails::presidio_streams::assembly::StreamAssembly;
use betterlite_guardrails::semantic_guard_hook::error::SemanticGuardSetupError;
use betterlite_guardrails::semantic_guard_hook::init::{SemanticGuardArgs, SemanticGuardInitError};
use betterlite_guardrails::semantic_guard_hook::{SemanticGuardrail, load_routes};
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
use betterlite_http::proxy::ProxiedClient;
use futures_util::future::BoxFuture;

use super::error::DispatchError;
use super::responses::presidio_response;
use super::semantic::{EmbedderSlot, GuardRouter, RouterSemanticBuilder, SemanticError};
use super::stream::{StreamCall, tool_failure};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::HookOverrides;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

pub struct ClassPorts {
    pub client: ProxiedClient,
    pub tls: TlsPolicy,
    pub token: PreCallToken,
    pub secrets: Arc<dyn SecretLookup + Send + Sync>,
    pub embedder: EmbedderSlot,
    pub tool_cache: Arc<DualLocalCache>,
    pub presidio: presidio_runtime::Settings,
    pub xecguard: xecguard_runtime::Settings,
    pub clock: Arc<dyn InvocationClock>,
    pub sink: Arc<dyn GuardrailSpanSink + Send + Sync>,
}

pub enum LiveGuardrail {
    ToolPermission(Box<ToolPermissionGuardrail>),
    ToolPolicy(Box<ToolPolicyGuardrail>),
    Compression,
    Presidio(Box<PresidioGuard>),
    SemanticGuard(Box<(SemanticGuardrail<GuardRouter>, Arc<DualLocalCache>)>),
    VigilGuard(Box<VigilGuard>),
    Typesafe(Box<TypeSafeGuard>),
    Xecguard(Box<XecGuardGuard>),
}

pub type Build<'ports> = BoxFuture<'ports, Result<LiveGuardrail, DispatchError>>;

impl LiveGuardrail {
    #[must_use]
    // Only owned arguments escape the handler read lock. The cache polls one constructor per slot.
    pub fn build<'ports>(callback: &GuardrailCallback, ports: &'ports ClassPorts) -> Build<'ports> {
        match Self::plan(callback, ports) {
            Ok(build) => build,
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    pub(super) fn plan<'ports>(
        callback: &GuardrailCallback,
        ports: &'ports ClassPorts,
    ) -> Result<Build<'ports>, DispatchError> {
        let build: Build<'ports> = match &callback.spec {
            CallbackSpec::ToolPermission(args) => {
                let permission = args.clone();
                Box::pin(async move {
                    Ok(Self::ToolPermission(Box::new(
                        ToolPermissionGuardrail::new(permission)?,
                    )))
                })
            }
            CallbackSpec::ToolPolicy(policy) => {
                let policies = Arc::clone(&policy.policies);
                let names = Arc::clone(&policy.names);
                let base = policy.base.clone();
                Box::pin(async move {
                    Ok(Self::ToolPolicy(Box::new(ToolPolicyGuardrail {
                        base,
                        policies,
                        names,
                    })))
                })
            }
            CallbackSpec::Compression(_) => Box::pin(async { Ok(Self::Compression) }),
            CallbackSpec::Presidio(args) => {
                Box::pin(ports.presidio(args.clone(), callback.base.clone()))
            }
            CallbackSpec::Hook(spec) => return ports.vendor(&spec.kind, &callback.base),
            CallbackSpec::Lakera(_) => return Err(DispatchError::NotBuilt { kind: "lakera" }),
            CallbackSpec::LakeraV2(_) => return Err(DispatchError::NotBuilt { kind: "lakera_v2" }),
            CallbackSpec::Bedrock(_) => return Err(DispatchError::NotBuilt { kind: "bedrock" }),
        };
        Ok(build)
    }

    pub(super) async fn semantic(
        args: SemanticGuardArgs,
        ports: &ClassPorts,
    ) -> Result<Self, DispatchError> {
        if ports.embedder.get().is_none() {
            return Err(DispatchError::Router(SemanticError::Setup(
                SemanticGuardInitError::MissingRouter,
            )));
        }
        let (settings, loaded) = ports
            .client
            .tracker
            .spawn_blocking(move || {
                let routes = load_routes(&args);
                (args, routes)
            })
            .await?;
        let routes = loaded.map_err(SemanticGuardSetupError::<SemanticError>::Routes)?;
        let model = settings.embedding_model.clone();
        let builder = RouterSemanticBuilder {
            slot: &ports.embedder,
            embedding_model: &model,
        };
        let guard = SemanticGuardrail::new(settings, routes, &builder, false).await?;
        Ok(Self::SemanticGuard(Box::new((
            guard,
            Arc::clone(&ports.tool_cache),
        ))))
    }

    #[must_use]
    pub fn overrides(&self) -> HookOverrides {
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
        data: &mut Object,
        call_type: &str,
    ) -> Result<PreCallOutcome, GuardrailFailure> {
        match self {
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
                    .async_pre_call_hook(data, call_type, &guard.1)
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

    pub async fn post_call_success(
        &self,
        data: &mut Object,
        response: Option<&mut GuardrailValue>,
    ) -> Result<Option<GuardrailValue>, GuardrailFailure> {
        let Some(body) = response else {
            return Ok(None);
        };
        match self {
            Self::ToolPermission(guard) => {
                let chat = matches!(&*body, GuardrailValue::Object(fields) if fields.contains_key("choices"));
                let format = if chat {
                    ResponseFormat::OpenAi
                } else {
                    ResponseFormat::Anthropic
                };
                post_call_success_hook(guard, data, format, &BTreeSet::new(), &mut *body)?;
            }
            Self::Presidio(guard) => presidio_response(guard, data, &mut *body).await?,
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
        &self,
        stream: StreamCall<'call, A>,
    ) -> Result<Option<StreamCall<'call, A>>, GuardrailFailure>
    where
        A: StreamAssembly,
    {
        match (self, stream) {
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
            (Self::ToolPermission(_), StreamCall::Presidio(_))
            | (Self::Presidio(_), StreamCall::ToolPermission(_)) => {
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

    pub const fn moderation(&self, _data: &mut Object, _call_type: &str) {}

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

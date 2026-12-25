use std::sync::{Arc, Mutex};

use super::callback::LiveCallback;
use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use super::semantic::LazyRouter;
use super::vigil::VigilPost;
use super::{
    apply_vendors, code_kind, decisions, detect_vendors, inspect_vendors, model_armor, pillar,
    prompt_security, prompt_vendors, router_kinds, scan_vendors,
};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_initializers::presidio::{PresidioArgs, PresidioRole};
use betterlite_guardrails::guardrail_registry::callback::CallbackScoping;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::hook_registry::{kind::HookKind, wire};
use betterlite_guardrails::presidio_runtime::{
    PresidioDefaults, PresidioGuard, PresidioGuardParams,
};
use betterlite_guardrails::semantic_guard_hook::init::SemanticGuardArgs;
use betterlite_guardrails::third_party_hooks_a::conduct;
use betterlite_guardrails::third_party_init_a::conduct::ConductArgs;
use betterlite_guardrails::third_party_init_b::typesafe::TypeSafeArgs;
use betterlite_guardrails::third_party_init_b::vigil_guard::VigilGuardArgs;
use betterlite_guardrails::third_party_init_b::xecguard::XecGuardArgs;
use betterlite_guardrails::typesafe_runtime::{TypeSafeDefaults, TypeSafeGuard};
use betterlite_guardrails::vigil_runtime::{
    API_KEY_VARIABLE, URL_VARIABLE, VigilDefaults, VigilGuard, VigilGuardParams,
};
use betterlite_guardrails::xecguard_runtime::XecGuardGuard;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::task::block_in_place;

type Fallback<T> = Result<Option<T>, ClassBuildError>;

// Fail at startup for a registered spec without a runtime, before accepting requests.
macro_rules! vendor_dispatch {
    ($($variant:ident => $wire:ident),+ $(,)?; $($detect:ident => $module:ident),+ $(,)?; $($prompt:ident => $prompt_module:ident),+ $(,)?; $($apply:ident => $apply_fn:ident),+ $(,)?) => {
        pub(super) async fn vendor(
            &self, kind: &HookKind, base: &GuardrailBase
        ) -> Result<LiveGuardrail, ClassBuildError> {
            match kind {
                HookKind::SemanticGuard(args) => self.off_executor(|| semantic_guard(self, args, base)),
                HookKind::VigilGuard(args) => self.vigil((**args).clone()).await,
                HookKind::Typesafe(args) => self.typesafe(args, base.clone()).await,
                HookKind::Xecguard(args) => build_xecguard(self, args, base),
                HookKind::Conduct(args) => conduct_not_built(args),
                HookKind::Headroom(_) | HookKind::Compresr(_) => Ok(LiveGuardrail::Compression),
                HookKind::ModelArmor(args) => model_armor::build(self, args, base),
                HookKind::PromptSecurity(args) => prompt_security::build(self, args),
                HookKind::Qualifire(args) => apply_vendors::qualifire(self, args, base).await,
                HookKind::Pillar(args) => pillar::build(self, args, base),
                HookKind::DecisionModel(args) => decisions::build(self, args),
                HookKind::LitellmContentFilter(args) => {
                    self.off_executor(|| router_kinds::content_filter::build(self, args))
                }
                HookKind::LlmAsAJudge(params) => router_kinds::judge::build(self, params, base),
                HookKind::CustomCode(params) => self.off_executor(|| code_kind::build(self, params, base)),
                HookKind::Alice(_) | HookKind::Onyx(_) | HookKind::OpenaiModeration(_)
                | HookKind::NomaV2(_) | HookKind::Ovalix(_) | HookKind::McpJwtSigner(_)
                | HookKind::Rubrik(_) | HookKind::AzurePromptShield(_)
                | HookKind::AzureTextModerations(_) | HookKind::Agent365(_) => {
                    scan_vendors::build(self, kind, base).await
                }
                HookKind::CiscoAiDefense(args) => inspect_vendors::cisco::build(self, args, base),
                HookKind::PanwPrismaAirs(args) => inspect_vendors::panw::build(self, args, base),
                HookKind::MicrosoftPurview(args) => inspect_vendors::purview::build(self, args, base),
                HookKind::Straiker(args) => inspect_vendors::straiker::build(self, args, base),
                HookKind::Repelloai(args) => detect_vendors::repello::build(self, args, base).await,
                HookKind::Javelin(args) => prompt_vendors::javelin::build(self, args, base).await,
                $(HookKind::$detect(args) => detect_vendors::$module::build(self, args, base),)+
                $(HookKind::$prompt(args) => prompt_vendors::$prompt_module::build(self, args, base),)+
                $(HookKind::$apply(args) => apply_vendors::$apply_fn(self, args, base),)+
                $(HookKind::$variant(_) => Err(ClassBuildError::NotBuilt { kind: wire::$wire }),)+
            }
        }
    };
}

impl ClassPorts {
    vendor_dispatch! {
        McpEndUserPermission => MCP_END_USER_PERMISSION,
        McpSecurity => MCP_SECURITY;
        IbmGuardrails => ibm,
        Lasso => lasso,
        Noma => noma,
        Pangea => pangea,
        GuardrailsAi => guardrails_ai;
        Aim => aim,
        Aporia => aporia,
        CatoNetworks => cato,
        Dynamoai => dynamoai,
        Enkryptai => enkryptai;
        Akto => akto,
        BlockCodeExecution => block_code_execution,
        CrowdstrikeAidr => crowdstrike_aidr,
        Deepkeep => deepkeep,
        GenericGuardrailApi => generic_guardrail_api,
        Grayswan => grayswan,
        Hiddenlayer => hiddenlayer,
        Promptguard => promptguard,
        QostodianNexus => qostodian_nexus,
        Singulr => singulr,
        ZscalerAiGuard => zscaler_ai_guard,
    }
    // a held class and a legacy callback built over these ports share the process's pre-call token, stream parts and clock
    #[must_use]
    pub fn live_callback(
        &self,
        live: LiveGuardrail,
        base: GuardrailBase,
        scoping: CallbackScoping,
    ) -> LiveCallback {
        LiveCallback {
            live: Arc::new(live),
            base: Arc::new(base),
            token: self.token.clone(),
            scoping,
            stream_parts: Arc::clone(&self.stream_parts),
            clock: Arc::clone(&self.clock),
        }
    }
    // Tokio hands off the server worker before a constructor reads files, and a current-thread runtime builds in place.
    fn off_executor<F, T>(&self, construct: F) -> T
    where
        F: FnOnce() -> T,
    {
        let multi_thread = Handle::try_current()
            .is_ok_and(|handle| handle.runtime_flavor() == RuntimeFlavor::MultiThread);
        if !multi_thread {
            return construct();
        }
        let _tracked = self.client.tracker.token();
        block_in_place(construct)
    }
    // a name the guardrail's own params set is never asked for
    async fn fallback_secret(&self, present: bool, key: &str) -> Fallback<SecretString> {
        if present {
            return Ok(None);
        }
        Ok(self.secrets.secret_str(key).await?)
    }
    async fn fallback_text(&self, present: bool, key: &str) -> Fallback<String> {
        Ok(self
            .fallback_secret(present, key)
            .await?
            .map(|value| value.expose_secret().to_owned()))
    }
    async fn vigil(&self, args: VigilGuardArgs) -> Result<LiveGuardrail, ClassBuildError> {
        let api_base = self
            .fallback_text(args.api_base.is_some(), URL_VARIABLE)
            .await?;
        // LiteLLM raises the missing-base error before it reads VIGIL_GUARD_API_KEY
        let base_missing = api_base.is_none() && args.api_base.as_deref().is_none_or(str::is_empty);
        let api_key = self
            .fallback_secret(args.api_key.is_some() || base_missing, API_KEY_VARIABLE)
            .await?;
        let defaults = VigilDefaults { api_base, api_key };
        let guard = VigilGuard::new(VigilGuardParams {
            args,
            defaults,
            supported_event_hooks: None,
            strict_modes: false,
            handler: Arc::new(VigilPost {
                base: self.client.clone(),
                tls: self.tls.clone(),
                cached: Mutex::new(None),
            }),
        })?;
        Ok(LiveGuardrail::VigilGuard(Box::new(guard)))
    }
    async fn typesafe(
        &self,
        args: &TypeSafeArgs,
        base: GuardrailBase,
    ) -> Result<LiveGuardrail, ClassBuildError> {
        let defaults = TypeSafeDefaults {
            api_base: self
                .fallback_text(args.api_base.is_some(), "TYPESAFE_API_BASE")
                .await?,
            api_key: self
                .fallback_secret(args.api_key.is_some(), "TYPESAFE_API_KEY")
                .await?,
        };
        let guard = TypeSafeGuard::new(args, defaults, base, self.client.client.clone())?;
        Ok(LiveGuardrail::Typesafe(Box::new(guard)))
    }
    // the held callbacks pass their role, and the legacy callback passes none and its logging_only
    pub(super) async fn presidio(
        &self,
        args: &PresidioArgs,
        base: GuardrailBase,
        callback_role: Option<PresidioRole>,
        logging_only: bool,
    ) -> Result<LiveGuardrail, ClassBuildError> {
        let defaults = PresidioDefaults {
            analyzer_api_base: self
                .fallback_text(
                    args.presidio_analyzer_api_base.is_some(),
                    "PRESIDIO_ANALYZER_API_BASE",
                )
                .await?,
            anonymizer_api_base: self
                .fallback_text(
                    args.presidio_anonymizer_api_base.is_some(),
                    "PRESIDIO_ANONYMIZER_API_BASE",
                )
                .await?,
        };
        let params = PresidioGuardParams {
            defaults,
            settings: &self.presidio,
            logging_only,
            callback_role,
        };
        let client = self.client.client.clone();
        let guard = self.off_executor(|| PresidioGuard::new(args, &params, base, client))?;
        Ok(LiveGuardrail::Presidio(Box::new(guard)))
    }
}
fn semantic_guard(
    ports: &ClassPorts,
    args: &SemanticGuardArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let router = LazyRouter::load(args, base.clone(), Arc::clone(&ports.embedder))?;
    Ok(LiveGuardrail::SemanticGuard(Box::new((
        router,
        Arc::clone(&ports.tool_calls),
    ))))
}
fn build_xecguard(
    ports: &ClassPorts,
    args: &XecGuardArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let settings = &ports.xecguard;
    let client = ports.client.client.clone();
    let guard =
        XecGuardGuard::new(args, settings, base.clone(), client).map_err(ClassBuildError::from)?;
    Ok(LiveGuardrail::Xecguard(Box::new(guard)))
}
fn conduct_not_built(args: &ConductArgs) -> Result<LiveGuardrail, ClassBuildError> {
    conduct::build(args)?;
    Err(ClassBuildError::NotBuilt {
        kind: wire::CONDUCT,
    })
}

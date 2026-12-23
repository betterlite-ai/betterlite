use std::sync::{Arc, Mutex};

use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use super::semantic::LazyRouter;
use super::vigil::VigilPost;
use super::{
    apply_vendors, decisions, detect_vendors, inspect_vendors, model_armor, pillar,
    prompt_security, prompt_vendors, router_kinds, scan_vendors,
};
use betterlite_config::sections::vigil_runtime::{API_KEY_VARIABLE, Settings, URL_VARIABLE};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_initializers::presidio::PresidioArgs;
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
use betterlite_guardrails::typesafe_runtime::{TypeSafeDefaults, TypeSafeGuard};
use betterlite_guardrails::vigil_runtime::{VigilGuard, VigilGuardParams};
use betterlite_guardrails::xecguard_runtime::XecGuardGuard;
use secrecy::{ExposeSecret as _, SecretString};

// Fail at startup for a registered spec without a runtime, before accepting requests.
macro_rules! vendor_dispatch {
    ($($variant:ident => $wire:ident),+ $(,)?; $($detect:ident => $module:ident),+ $(,)?) => {
        pub(super) fn vendor(
            &self, kind: &HookKind, base: &GuardrailBase
        ) -> Result<LiveGuardrail, ClassBuildError> {
            match kind {
                HookKind::SemanticGuard(args) => semantic_guard(self, args, base),
                HookKind::VigilGuard(args) => self.vigil((**args).clone()),
                HookKind::Typesafe(args) => self.typesafe(args, base.clone()),
                HookKind::Xecguard(_) => xecguard(self, kind, base),
                HookKind::Conduct(args) => conduct_not_built(args),
                HookKind::Headroom(_) | HookKind::Compresr(_) => Ok(LiveGuardrail::Compression),
                HookKind::ModelArmor(args) => model_armor::build(self, args, base),
                HookKind::Akto(args) => apply_vendors::akto(self, args, base),
                HookKind::BlockCodeExecution(args) => apply_vendors::block_code_execution(self, args, base),
                HookKind::CrowdstrikeAidr(args) => apply_vendors::crowdstrike_aidr(self, args, base),
                HookKind::Deepkeep(args) => apply_vendors::deepkeep(self, args, base),
                HookKind::GenericGuardrailApi(args) => apply_vendors::generic_guardrail_api(self, args, base),
                HookKind::Grayswan(args) => apply_vendors::grayswan(self, args, base),
                HookKind::Hiddenlayer(args) => apply_vendors::hiddenlayer(self, args, base),
                HookKind::PromptSecurity(args) => prompt_security::build(self, args),
                HookKind::Promptguard(args) => apply_vendors::promptguard(self, args, base),
                HookKind::QostodianNexus(args) => apply_vendors::qostodian_nexus(self, args, base),
                HookKind::Qualifire(args) => apply_vendors::qualifire(self, args, base),
                HookKind::Singulr(args) => apply_vendors::singulr(self, args, base),
                HookKind::ZscalerAiGuard(args) => apply_vendors::zscaler_ai_guard(self, args, base),
                HookKind::Pillar(args) => pillar::build(self, args, base),
                HookKind::Aim(_) | HookKind::Aporia(_) | HookKind::CatoNetworks(_)
                | HookKind::Dynamoai(_) | HookKind::Enkryptai(_) | HookKind::Javelin(_) => {
                    prompt_vendor(self, kind, base)
                }
                HookKind::DecisionModel(args) => decisions::build(self, args),
                HookKind::LitellmContentFilter(args) => router_kinds::content_filter::build(self, args),
                HookKind::LlmAsAJudge(params) => router_kinds::judge::build(self, params, base),
                HookKind::Alice(_) | HookKind::Onyx(_) | HookKind::OpenaiModeration(_)
                | HookKind::NomaV2(_) | HookKind::Ovalix(_) | HookKind::McpJwtSigner(_)
                | HookKind::Rubrik(_) | HookKind::AzurePromptShield(_)
                | HookKind::AzureTextModerations(_) | HookKind::Agent365(_) => {
                    scan_vendors::build(self, kind, base)
                }
                HookKind::CiscoAiDefense(args) => inspect_vendors::cisco::build(self, args, base),
                HookKind::PanwPrismaAirs(args) => inspect_vendors::panw::build(self, args, base),
                HookKind::MicrosoftPurview(args) => inspect_vendors::purview::build(self, args, base),
                HookKind::Straiker(args) => inspect_vendors::straiker::build(self, args, base),
                $(HookKind::$detect(args) => detect_vendors::$module::build(self, args, base),)+
                $(HookKind::$variant(_) => Err(ClassBuildError::NotBuilt { kind: wire::$wire }),)+
            }
        }
    };
}

fn prompt_vendor(
    ports: &ClassPorts,
    kind: &HookKind,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    if let HookKind::Aim(args) = kind {
        return prompt_vendors::aim::build(ports, args, base);
    }
    if let HookKind::Aporia(args) = kind {
        return prompt_vendors::aporia::build(ports, args, base);
    }
    if let HookKind::CatoNetworks(args) = kind {
        return prompt_vendors::cato::build(ports, args, base);
    }
    if let HookKind::Dynamoai(args) = kind {
        return prompt_vendors::dynamoai::build(ports, args, base);
    }
    if let HookKind::Enkryptai(args) = kind {
        return prompt_vendors::enkryptai::build(ports, args, base);
    }
    let HookKind::Javelin(args) = kind else {
        unreachable!("prompt_vendor only handles prompt vendor kinds");
    };
    prompt_vendors::javelin::build(ports, args, base)
}

fn xecguard(
    ports: &ClassPorts,
    kind: &HookKind,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let HookKind::Xecguard(args) = kind else {
        unreachable!("xecguard only handles the Xecguard kind");
    };
    Ok(LiveGuardrail::Xecguard(Box::new(XecGuardGuard::new(
        args,
        &ports.xecguard,
        base.clone(),
        ports.client.client.clone(),
    )?)))
}
impl ClassPorts {
    vendor_dispatch! {
        CustomCode => CUSTOM_CODE,

        McpEndUserPermission => MCP_END_USER_PERMISSION,
        McpSecurity => MCP_SECURITY;
        IbmGuardrails => ibm,
        Lasso => lasso,
        Noma => noma,
        Pangea => pangea,
        GuardrailsAi => guardrails_ai,
        Repelloai => repello,
    }
    fn fallback_secret(&self, present: bool, key: &str) -> Option<SecretString> {
        if present {
            return None;
        }
        self.secrets.get_secret_str(key)
    }
    fn fallback_text(&self, present: bool, key: &str) -> Option<String> {
        self.fallback_secret(present, key)
            .map(|value| value.expose_secret().to_owned())
    }
    fn vigil(&self, args: VigilGuardArgs) -> Result<LiveGuardrail, ClassBuildError> {
        let defaults = Settings {
            api_base: self.fallback_text(args.api_base.is_some(), URL_VARIABLE),
            api_key: self.fallback_secret(args.api_key.is_some(), API_KEY_VARIABLE),
        };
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
    fn typesafe(
        &self,
        args: &TypeSafeArgs,
        base: GuardrailBase,
    ) -> Result<LiveGuardrail, ClassBuildError> {
        Ok(LiveGuardrail::Typesafe(Box::new(TypeSafeGuard::new(
            args,
            TypeSafeDefaults {
                api_base: self.fallback_text(args.api_base.is_some(), "TYPESAFE_API_BASE"),
                api_key: self.fallback_secret(args.api_key.is_some(), "TYPESAFE_API_KEY"),
            },
            base,
            self.client.client.clone(),
        )?)))
    }
    pub(super) fn presidio(
        &self,
        args: &PresidioArgs,
        base: GuardrailBase,
    ) -> Result<LiveGuardrail, ClassBuildError> {
        let defaults = PresidioDefaults {
            analyzer_api_base: self.fallback_text(
                args.presidio_analyzer_api_base.is_some(),
                "PRESIDIO_ANALYZER_API_BASE",
            ),
            anonymizer_api_base: self.fallback_text(
                args.presidio_anonymizer_api_base.is_some(),
                "PRESIDIO_ANONYMIZER_API_BASE",
            ),
        };
        let params = PresidioGuardParams {
            defaults,
            settings: &self.presidio,
            logging_only: false,
            callback_role: Some(args.role),
        };
        let guard = PresidioGuard::new(args, &params, base, self.client.client.clone())?;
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
        Arc::clone(&ports.tool_cache),
    ))))
}
fn conduct_not_built(args: &ConductArgs) -> Result<LiveGuardrail, ClassBuildError> {
    conduct::build(args)?;
    Err(ClassBuildError::NotBuilt {
        kind: wire::CONDUCT,
    })
}

use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::promptguard::init::PromptGuardArgs;
use betterlite_guardrails::qohash::init::QohashArgs;
use betterlite_guardrails::qualifire::init::QualifireArgs;
use betterlite_guardrails::singulr::init::SingulrArgs;
use betterlite_guardrails::third_party_init_a::akto::AktoArgs;
use betterlite_guardrails::third_party_init_a::crowdstrike::CrowdStrikeArgs;
use betterlite_guardrails::third_party_init_a::deepkeep::DeepKeepArgs;
use betterlite_guardrails::third_party_init_a::generic_api::GenericApiArgs;
use betterlite_guardrails::third_party_init_a::grayswan::GraySwanArgs;
use betterlite_guardrails::zscaler_ai_guard::init::ZscalerArgs;

use super::live::LiveGuardrail;
use super::ports::ClassPorts;
use super::vendor_hook::contract_hook::ContractHook;
use super::vendor_hook::{HookFuture, VendorHook};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, RequestHooks, StreamingHooks,
};

macro_rules! vendor_hook {
    ($hook:ident { $($field:ident: $ty:ty),* $(,)? }; $class:literal;
        ($this:ident, $inputs:ident, $data:ident, $input_type:ident, $log:ident) $body:block) => {
        struct $hook {
            $($field: $ty),*
        }
        impl super::VendorHook for $hook {
            fn class_name(&self) -> &'static str {
                $class
            }
            fn overrides(&self) -> super::HookOverrides {
                super::APPLY_ONLY
            }
            fn apply_guardrail<'call>(
                &'call self,
                $inputs: super::GuardrailApiInputs,
                $data: &'call mut super::Object,
                $input_type: super::GuardrailInputType,
                $log: Option<&'call mut super::GuardrailLogTarget>,
            ) -> super::HookFuture<'call, super::GuardrailApiInputs> {
                let $this = self;
                Box::pin(async move $body)
            }
        }
    };
}

mod akto;
mod block_code;
mod crowdstrike;
mod deepkeep;
mod generic_api;
mod grayswan;
mod hiddenlayer;
mod promptguard;
mod qohash;
mod qualifire;
mod singulr;
mod tests;
mod zscaler;

pub(super) const APPLY_ONLY: HookOverrides = HookOverrides {
    apply_guardrail: true,
    filter_listed_models: false,
    request: RequestHooks {
        pre_call: false,
        moderation: false,
    },
    post_call: PostCallHooks {
        success: false,
        failure: false,
    },
    headers: HeaderHooks {
        response_headers: false,
        accepts_call_info: false,
    },
    streaming: StreamingHooks {
        chunk: false,
        iterator: false,
    },
};

#[must_use]
pub(super) fn contract_live<G>(guard: G, class_name: &'static str) -> LiveGuardrail
where
    G: GuardrailContract + Send + Sync + 'static,
{
    LiveGuardrail::Vendor(Box::new(ContractHook {
        guard,
        class_name,
        overrides: APPLY_ONLY,
    }))
}

macro_rules! vendor {
    ($name:ident($module:ident) -> $args:ty) => {
        pub(super) fn $name(
            ports: &ClassPorts,
            args: &$args,
            base: &GuardrailBase,
        ) -> Result<LiveGuardrail, ClassBuildError> {
            $module::build(ports, args, base).map_err(ClassBuildError::from)
        }
    };
}

vendor!(akto(akto) -> AktoArgs);
vendor!(block_code_execution(block_code) -> LitellmParams);
vendor!(crowdstrike_aidr(crowdstrike) -> CrowdStrikeArgs);
vendor!(deepkeep(deepkeep) -> DeepKeepArgs);
vendor!(generic_guardrail_api(generic_api) -> GenericApiArgs);
vendor!(grayswan(grayswan) -> GraySwanArgs);
vendor!(hiddenlayer(hiddenlayer) -> LitellmParams);
vendor!(promptguard(promptguard) -> PromptGuardArgs);
vendor!(qostodian_nexus(qohash) -> QohashArgs);
vendor!(singulr(singulr) -> SingulrArgs);
vendor!(zscaler_ai_guard(zscaler) -> ZscalerArgs);

// Qualifire reads its key and base through the secret manager, so its build awaits
pub(super) async fn qualifire(
    ports: &ClassPorts,
    args: &QualifireArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    qualifire::build(ports, args, base)
        .await
        .map_err(ClassBuildError::from)
}

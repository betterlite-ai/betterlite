use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::hook_registry::wire;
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

// B10303 replaces each stub with its built class, so vendors.rs routes every kind here now
macro_rules! not_built_stub {
    ($name:ident, $args:ty, $kind:expr) => {
        pub(super) const fn $name(
            _ports: &ClassPorts,
            _args: &$args,
            _base: &GuardrailBase,
        ) -> Result<LiveGuardrail, ClassBuildError> {
            Err(ClassBuildError::NotBuilt { kind: $kind })
        }
    };
}

not_built_stub!(akto, AktoArgs, wire::AKTO);
not_built_stub!(
    block_code_execution,
    LitellmParams,
    wire::BLOCK_CODE_EXECUTION
);
not_built_stub!(crowdstrike_aidr, CrowdStrikeArgs, wire::CROWDSTRIKE_AIDR);
not_built_stub!(deepkeep, DeepKeepArgs, wire::DEEP_KEEP);
not_built_stub!(
    generic_guardrail_api,
    GenericApiArgs,
    wire::GENERIC_GUARDRAIL_API
);
not_built_stub!(grayswan, GraySwanArgs, wire::GRAYSWAN);
not_built_stub!(hiddenlayer, LitellmParams, wire::HIDDENLAYER);
not_built_stub!(promptguard, PromptGuardArgs, wire::PROMPTGUARD);
not_built_stub!(qostodian_nexus, QohashArgs, wire::QOSTODIAN_NEXUS);
not_built_stub!(qualifire, QualifireArgs, wire::QUALIFIRE);
not_built_stub!(singulr, SingulrArgs, wire::SINGULR);
not_built_stub!(zscaler_ai_guard, ZscalerArgs, wire::ZSCALER_AI_GUARD);

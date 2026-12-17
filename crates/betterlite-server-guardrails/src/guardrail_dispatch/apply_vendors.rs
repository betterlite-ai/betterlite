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

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn akto(
    _ports: &ClassPorts,
    _args: &AktoArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt { kind: wire::AKTO })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn block_code_execution(
    _ports: &ClassPorts,
    _args: &LitellmParams,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::BLOCK_CODE_EXECUTION,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn crowdstrike_aidr(
    _ports: &ClassPorts,
    _args: &CrowdStrikeArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::CROWDSTRIKE_AIDR,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn deepkeep(
    _ports: &ClassPorts,
    _args: &DeepKeepArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::DEEP_KEEP,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn generic_guardrail_api(
    _ports: &ClassPorts,
    _args: &GenericApiArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::GENERIC_GUARDRAIL_API,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn grayswan(
    _ports: &ClassPorts,
    _args: &GraySwanArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::GRAYSWAN,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn hiddenlayer(
    _ports: &ClassPorts,
    _args: &LitellmParams,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::HIDDENLAYER,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn promptguard(
    _ports: &ClassPorts,
    _args: &PromptGuardArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::PROMPTGUARD,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn qostodian_nexus(
    _ports: &ClassPorts,
    _args: &QohashArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::QOSTODIAN_NEXUS,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn qualifire(
    _ports: &ClassPorts,
    _args: &QualifireArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::QUALIFIRE,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn singulr(
    _ports: &ClassPorts,
    _args: &SingulrArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::SINGULR,
    })
}

// ast-grep-ignore: no-one-line-functions - B10303 replaces this stub's body, so vendors.rs routes the kind here now
pub(super) const fn zscaler_ai_guard(
    _ports: &ClassPorts,
    _args: &ZscalerArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::ZSCALER_AI_GUARD,
    })
}

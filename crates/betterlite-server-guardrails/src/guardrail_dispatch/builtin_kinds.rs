use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_initializers::bedrock::BedrockArgs;
use betterlite_guardrails::guardrail_initializers::lakera::LakeraArgs;
use betterlite_guardrails::guardrail_initializers::lakera_v2::LakeraV2Args;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;

use super::live::LiveGuardrail;
use super::ports::ClassPorts;

// ast-grep-ignore: no-one-line-functions - B10302 replaces this stub's body, so live.rs routes Bedrock here now
pub(super) const fn bedrock(
    _ports: &ClassPorts,
    _args: &BedrockArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt { kind: "bedrock" })
}

// ast-grep-ignore: no-one-line-functions - B10302 replaces this stub's body, so live.rs routes Lakera here now
pub(super) const fn lakera(
    _ports: &ClassPorts,
    _args: &LakeraArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt { kind: "lakera" })
}

// ast-grep-ignore: no-one-line-functions - B10302 replaces this stub's body, so live.rs routes LakeraV2 here now
pub(super) const fn lakera_v2(
    _ports: &ClassPorts,
    _args: &LakeraV2Args,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt { kind: "lakera_v2" })
}

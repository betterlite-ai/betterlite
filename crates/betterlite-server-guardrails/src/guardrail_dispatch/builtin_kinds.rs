use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_initializers::bedrock::BedrockArgs;
use betterlite_guardrails::guardrail_initializers::lakera::LakeraArgs;
use betterlite_guardrails::guardrail_initializers::lakera_v2::LakeraV2Args;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;

use super::live::LiveGuardrail;
use super::ports::ClassPorts;
mod bedrock;
mod bedrock_assembly;
mod bedrock_blocks;
mod bedrock_convert;
mod bedrock_runtime;
mod bedrock_stream;
pub mod lakera;
mod lakera_v2;
mod scan_cache;
#[cfg(test)]
mod tests;

pub(super) fn bedrock(
    ports: &ClassPorts,
    args: &BedrockArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    bedrock::build(ports, args, base)
}

pub(super) fn lakera(
    ports: &ClassPorts,
    args: &LakeraArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    lakera::build(ports, args, base)
}

pub(super) fn lakera_v2(
    ports: &ClassPorts,
    args: &LakeraV2Args,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    lakera_v2::build(ports, args, base)
}

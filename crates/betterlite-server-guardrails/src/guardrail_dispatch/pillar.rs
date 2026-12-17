use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::hook_registry::wire;
use betterlite_guardrails::third_party_init_b::pillar::PillarArgs;

use super::live::LiveGuardrail;
use super::ports::ClassPorts;

// ast-grep-ignore: no-one-line-functions - B9460 replaces this stub's body, so vendors.rs routes Pillar here now
pub(super) const fn build(
    _ports: &ClassPorts,
    _args: &PillarArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt { kind: wire::PILLAR })
}

use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::hook_initializers::model_armor::ModelArmorArgs;
use betterlite_guardrails::hook_registry::wire;

use super::live::LiveGuardrail;
use super::ports::ClassPorts;

// ast-grep-ignore: no-one-line-functions - B10301 replaces this stub's body, so vendors.rs routes Model Armor here now
pub(super) const fn build(
    _ports: &ClassPorts,
    _args: &ModelArmorArgs,
    _base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    Err(ClassBuildError::NotBuilt {
        kind: wire::MODEL_ARMOR,
    })
}

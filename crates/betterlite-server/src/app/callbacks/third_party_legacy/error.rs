use betterlite_config::sections::guardrail_params::error::GuardrailParamsError;
use betterlite_guardrails::aporia_guardrail::error::AporiaGuardrailError;
use betterlite_guardrails::guardrail_base::error::GuardrailBaseError;

#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("the lakera_prompt_injection callback arguments are invalid: {0}")]
    LakeraArgs(GuardrailParamsError),
    // CustomGuardrail's own event_hook text, which LiteLLM raises at startup
    #[error(transparent)]
    Settings(#[from] GuardrailBaseError),
    // os.environ[...] raises a KeyError naming the variable, so this text names it as well
    #[error("aporia_prompt_injection cannot start: {0}")]
    Aporia(AporiaGuardrailError),
}

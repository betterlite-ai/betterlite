use std::future::{Future, ready};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall,
};

// What a caller names as the translation type when it has none; a stream step fails before touching it
pub struct NoEndpointTranslation;

impl NoEndpointTranslation {
    fn missing(stage: &str) -> GuardrailFailure {
        GuardrailFailure::Other(format!("no endpoint translation for {stage}"))
    }
}

impl BaseTranslation for NoEndpointTranslation {
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;

    fn process_input_messages<G>(
        &self,
        _data: &mut RequestData,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Err(Self::missing("input messages")))
    }

    fn process_output_response<G>(
        &self,
        _response: GuardrailValue,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        let failure = Self::missing("output responses");
        ready(Err(failure))
    }
}

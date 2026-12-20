use std::collections::BTreeMap;
use std::future::{Future, ready};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall,
};

use crate::guardrails::image_translation::{self, ImageTranslationError};

#[derive(Default)]
pub struct ImageTranslation;

impl BaseTranslation for ImageTranslation {
    type LogTarget = GuardrailLogTarget;
    type Failure = ImageTranslationError;

    fn process_input_messages<G>(
        &self,
        data: &mut BTreeMap<String, GuardrailValue>,
        guardrail: &GuardrailToApply<G>,
        logging_obj: Option<&mut Self::LogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        image_translation::process_input_messages(data, guardrail, logging_obj)
    }

    fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, Self::LogTarget>,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        image_translation::process_output_response(&response);
        ready(Ok(response))
    }
}

mod tests;

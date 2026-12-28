use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall,
};

// B8391's checks read assembles_streamed_response as a const of the translation type, so this carries the route's flag
pub(super) struct RouteMarker<const ASSEMBLES: bool>;

impl<const ASSEMBLES: bool> BaseTranslation for RouteMarker<ASSEMBLES> {
    type LogTarget = ();
    type Failure = Infallible;

    const ASSEMBLES_STREAMED_RESPONSE: bool = ASSEMBLES;

    fn process_input_messages<G>(
        &self,
        _data: &mut BTreeMap<String, GuardrailValue>,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut ()>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Ok(()))
    }

    fn process_output_response<G>(
        &self,
        response: GuardrailValue,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, ()>,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        let unchanged = self.post_call_hook_response(response);
        ready(Ok(unchanged))
    }
}

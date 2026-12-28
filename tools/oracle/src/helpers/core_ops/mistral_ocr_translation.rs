use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::scoped_indices::{
    GlobalSkipFlags, GuardrailSkipFlags,
};
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation as _, GuardrailToApply, TranslationCall,
};
use betterlite_guardrails::mistral_ocr_guardrail::OcrHandler;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;
use tokio::runtime::Builder;

mod tests;

type Fields = BTreeMap<String, GuardrailValue>;

#[derive(Deserialize)]
pub(crate) struct Input {
    data: Fields,
    user: Option<Fields>,
    response: Option<GuardrailValue>,
    texts: Vec<String>,
}

struct Replace(Vec<String>);

impl GuardrailContract for Replace {
    fn apply_guardrail(
        &self,
        mut inputs: GuardrailApiInputs,
        data: &mut Fields,
        kind: GuardrailInputType,
        _log: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        match serde_json::to_value((kind, &inputs)).and_then(serde_json::from_value) {
            Ok(seen) => {
                data.insert("seen".to_owned(), seen);
                inputs.texts = Some(self.0.clone());
                ready(Ok(inputs))
            }
            Err(error) => ready(Err(GuardrailFailure::Other(error.to_string()))),
        }
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let hook = GuardrailToApply {
            guardrail: Arc::new(Replace(input.texts.clone())),
            guardrail_name: None,
            principal: serde_json::from_str(
                r#"{"principal_type":"human","subject":"sub","auth_method":"api_key"}"#,
            )?,
            tool_calls: Arc::new(
                DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).or_value_error()?,
            ),
            skip_flags: GuardrailSkipFlags::default(),
            global_flags: GlobalSkipFlags::default(),
        };
        let mut data = input.data.clone();
        let runtime = Builder::new_current_thread().build()?;
        let result = if let Some(response) = &input.response {
            let call = TranslationCall {
                request_data: Some(&mut data),
                user_api_key_dict: input.user.as_ref(),
                logging_obj: None,
                stream_transform_sink: None,
                deliver_ended_stream_rewrites: false,
            };
            Some(
                runtime
                    .block_on(OcrHandler.process_output_response(response.clone(), &hook, call))
                    .or_value_error()?,
            )
        } else {
            runtime
                .block_on(OcrHandler.process_input_messages(&mut data, &hook, None))
                .or_value_error()?;
            None
        };
        Ok(serde_json::to_value((data, result))?)
    }
}

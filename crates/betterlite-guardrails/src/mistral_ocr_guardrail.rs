use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::contract::GuardrailContract;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use crate::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall, transform_user_key_metadata,
};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::routes::CallType;
use std::collections::BTreeMap;

mod tests;

type Data = BTreeMap<String, GuardrailValue>;

pub struct OcrHandler;

pub const TRANSLATIONS: [(CallType, OcrHandler); 2] =
    [(CallType::Ocr, OcrHandler), (CallType::Aocr, OcrHandler)];

fn text<'data>(data: &'data Data, name: &str) -> Option<&'data String> {
    let GuardrailValue::Text(value) = data.get(name)? else {
        return None;
    };
    (!value.is_empty()).then_some(value)
}

fn markdown(page: &mut GuardrailValue) -> Option<&mut String> {
    let GuardrailValue::Object(fields) = page else {
        return None;
    };
    let GuardrailValue::Text(content) = fields.get_mut("markdown")? else {
        return None;
    };
    (!content.is_empty()).then_some(content)
}

impl BaseTranslation for OcrHandler {
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;
    async fn process_input_messages<G>(
        &self,
        data: &mut Data,
        guardrail: &GuardrailToApply<G>,
        logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> Result<(), GuardrailFailure>
    where
        G: GuardrailContract + Send + Sync,
    {
        let Some(GuardrailValue::Object(document)) = data.get("document") else {
            return Ok(());
        };
        let Some(kind @ ("document_url" | "image_url")) =
            text(document, "type").map(String::as_str)
        else {
            return Ok(());
        };
        let Some(reference) = text(document, kind) else {
            return Ok(());
        };
        let inputs = GuardrailApiInputs {
            texts: Some(vec![reference.clone()]),
            model: text(data, "model").cloned(),
            images: None,
            tools: None,
            tool_calls: None,
            structured_messages: None,
            stream_holdback_chars: None,
        };
        guardrail
            .apply_guardrail(inputs, data, GuardrailInputType::Request, logging_obj)
            .await?;
        Ok(())
    }

    async fn process_output_response<G>(
        &self,
        mut response: GuardrailValue,
        guardrail: &GuardrailToApply<G>,
        call: TranslationCall<'_, GuardrailLogTarget>,
    ) -> Result<GuardrailValue, GuardrailFailure>
    where
        G: GuardrailContract + Send + Sync,
    {
        let GuardrailValue::Object(fields) = &mut response else {
            return Ok(response);
        };
        let model = text(fields, "model").cloned();
        let Some(GuardrailValue::Array(pages)) = fields.get_mut("pages") else {
            return Ok(response);
        };
        let targets: Vec<_> = pages.iter_mut().filter_map(markdown).collect();
        if targets.is_empty() {
            return Ok(response);
        }
        let texts = targets
            .iter()
            .map(|value| value.as_str().to_owned())
            .collect();
        let inputs = GuardrailApiInputs {
            texts: Some(texts),
            model,
            images: None,
            tools: None,
            tool_calls: None,
            structured_messages: None,
            stream_holdback_chars: None,
        };
        let mut scratch = Data::new();
        let data = call.request_data.unwrap_or(&mut scratch);
        let metadata = transform_user_key_metadata(call.user_api_key_dict);
        if !metadata.is_empty() {
            data.entry("litellm_metadata".to_owned())
                .or_insert(GuardrailValue::Object(metadata));
        }
        let checked = guardrail
            .apply_guardrail(inputs, data, GuardrailInputType::Response, call.logging_obj)
            .await?;
        for (page, replacement) in targets.into_iter().zip(checked.texts.unwrap_or_default()) {
            *page = replacement;
        }
        Ok(response)
    }
}

use betterlite_core::xai_mistral::native::OcrTranslations;
impl OcrTranslations for OcrHandler {
    const HANDLERS: [(CallType, Self); 2] = TRANSLATIONS;
}

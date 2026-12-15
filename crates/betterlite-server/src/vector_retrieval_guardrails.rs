use std::collections::BTreeSet;
use std::future::Future;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_core::api::vector_retrieval_context::Guardrails;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_deployment::hook_target::metadata_bucket;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_message_scope::scoped_indices::{GlobalSkipFlags, ScopeFlags};
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatMessage;
use betterlite_server_guardrails::guardrail_dispatch::classes::GuardrailClasses;
use betterlite_server_guardrails::guardrails::chat_guardrail_translation::rewrites::{
    error::InputError,
    process_input::{InputScope, process_input_messages},
};
use betterlite_server_guardrails::guardrails::pipeline_executor::hooks::{
    RegisteredEntry, RegisteredGuardrails,
};
use thiserror::Error;

mod tests;

pub trait Callbacks: Sync {
    fn callbacks(&self) -> impl Future<Output = RegisteredGuardrails> + Send;
}

impl<R: GuardrailRows + 'static> Callbacks for &GuardrailClasses<R> {
    async fn callbacks(&self) -> RegisteredGuardrails {
        self.pipeline().await
    }
}

pub struct Scanner<S>(pub S);

#[derive(Debug, Error)]
pub enum ScanError {
    #[error(transparent)]
    Selection(#[from] GuardrailSelectionError),
    #[error(transparent)]
    Apply(Box<InputError>),
    #[error("invalid guardrail request or messages")]
    Format(#[from] serde_json::Error),
}

impl<S: Callbacks + Send> Guardrails for Scanner<S> {
    type Callback = RegisteredEntry;
    type Error = ScanError;

    async fn select(&mut self, data: &JsonObject) -> Result<Vec<RegisteredEntry>, ScanError> {
        let fields: Object = serde_json::from_value(serde_json::to_value(data)?)?;
        let mut selected = Vec::new();
        let suppressed = BTreeSet::new();
        for entry in self.0.callbacks().await.0 {
            if entry.0.guardrail_base().should_run_guardrail(
                &fields,
                GuardrailEventHooks::PreCall,
                &suppressed,
            )? {
                selected.push(entry);
            }
        }
        Ok(selected)
    }

    async fn scan(
        &mut self,
        callback: &RegisteredEntry,
        data: &JsonObject,
        messages: Vec<ChatMessage>,
    ) -> Result<Vec<ChatMessage>, ScanError> {
        let mut fields: Object = serde_json::from_value(serde_json::to_value(data)?)?;
        for key in [
            "input",
            "prompt",
            "system",
            "instructions",
            "tools",
            "functions",
            "function_call",
            "tool_choice",
        ] {
            fields.remove(key);
        }
        if let Some(bucket @ GuardrailValue::Object(_)) = metadata_bucket(&fields) {
            fields.insert("litellm_metadata".to_owned(), bucket.clone());
        }
        fields.insert(
            "messages".to_owned(),
            serde_json::from_value(serde_json::to_value(&messages)?)?,
        );
        let scope = InputScope {
            flags: ScopeFlags::resolve(&callback.0.skip_flags(), &GlobalSkipFlags::default()),
            guardrail_name: callback.0.guardrail_name(),
        };
        let _skip = process_input_messages(&mut fields, &Applied(callback), &scope, None)
            .await
            .map_err(|error| ScanError::Apply(Box::new(error)))?;
        let Some(scanned @ GuardrailValue::Array(_)) = fields.remove("messages") else {
            return Ok(messages);
        };
        Ok(serde_json::from_value(serde_json::to_value(scanned)?)?)
    }
}

struct Applied<'call>(&'call RegisteredEntry);

impl GuardrailContract for Applied<'_> {
    async fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut Object,
        input_type: GuardrailInputType,
        logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        self.0
            .0
            .apply_guardrail(inputs, request_data, input_type, logging_obj)
            .await
    }
    fn messages_cover_full_request(&self) -> bool {
        self.0.0.messages_cover_full_request()
    }
}

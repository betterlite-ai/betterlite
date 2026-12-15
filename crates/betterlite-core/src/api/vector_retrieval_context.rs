use std::error::Error;
use std::future::Future;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_openai::api::vector_store_records::records::vector::{
    VectorStoreSearchFailure, VectorStoreSearchResponse,
};
use betterlite_openai::chat::ChatMessage;
use betterlite_redact::secret::Redactor;
use serde::{Deserialize, Serialize};
use serde_with::{As, DefaultOnNull};
use thiserror::Error;

use self::search::{Search, Target};
use super::vector_context_shaping::{
    FailureMode, configured_failure_mode, context_messages, extract_query_from_messages,
    messages_with_context, requested_vector_store_ids, scan_request,
};
use super::vector_store_registry::store::VectorStoreRegistry;
use super::vector_stores::{SEARCH_FAILURES, SEARCH_RESULTS};
use super::vector_tool_selection::database::VectorStoreSelectionDatabase;
use super::vector_tool_selection::error::VectorToolSelectionError;
use super::vector_tool_selection::selection::pop_stores_with_fallback;

pub mod search;
mod tests;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub tools: Option<Vec<JsonObject>>,
    pub prompt_id: Option<String>,
    pub prompt_variables: Option<JsonObject>,
    pub prompt_spec: Option<PromptSpec>,
    pub prompt_label: Option<String>,
    pub prompt_version: Option<i64>,
    #[serde(deserialize_with = "As::<DefaultOnNull>::deserialize")]
    pub ignore_prompt_manager_model: bool,
    #[serde(
        rename = "ignore_prompt_manager_optional_params",
        deserialize_with = "As::<DefaultOnNull>::deserialize"
    )]
    pub ignore_optional_params: bool,
    pub dynamic_callback_params: JsonObject,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Prompt {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub non_default_params: JsonObject,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Log {
    pub model_call_details: JsonObject,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct VectorStoreSearchError {
    pub model: String,
    pub failures: Vec<VectorStoreSearchFailure>,
    pub status: u16,
    pub kind: &'static str,
    pub param: Option<String>,
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Error)]
pub enum HookError<E: Error + 'static> {
    #[error(transparent)]
    Search(Box<VectorStoreSearchError>),
    #[error("{0}")]
    Guardrail(#[source] E),
    #[error("could not record vector store results")]
    Log(#[from] serde_json::Error),
}

pub trait Guardrails: Send {
    type Callback: Send + Sync;
    type Error: Error + Send + Sync + 'static;
    fn select(
        &mut self,
        data: &JsonObject,
    ) -> impl Future<Output = Result<Vec<Self::Callback>, Self::Error>> + Send;
    fn scan(
        &mut self,
        callback: &Self::Callback,
        data: &JsonObject,
        messages: Vec<ChatMessage>,
    ) -> impl Future<Output = Result<Vec<ChatMessage>, Self::Error>> + Send;
}

pub struct Hook<'call, D, G> {
    pub registry: Option<&'call mut VectorStoreRegistry>,
    pub database: Option<&'call D>,
    pub router: Option<&'call mut dyn Search>,
    pub direct: &'call mut dyn Search,
    pub guardrails: &'call mut G,
    pub failure_mode: Option<&'call Json>,
    pub redactor: &'call Redactor,
}

#[derive(Default)]
struct Augmentation {
    results: Vec<VectorStoreSearchResponse>,
    failures: Vec<VectorStoreSearchFailure>,
}

impl<D: VectorStoreSelectionDatabase, G: Guardrails> Hook<'_, D, G> {
    pub async fn prompt(
        &mut self,
        mut prompt: Prompt,
        options: &mut Options,
        log: &mut Log,
    ) -> Result<Prompt, HookError<G::Error>> {
        let ids = requested_vector_store_ids(&prompt.non_default_params);
        let augmentation = match self.augment(&mut prompt, options, log).await {
            Ok(Some(collected)) => collected,
            Ok(None) => return Ok(prompt),
            Err(error) => {
                let message = format!(
                    "Error in VectorStorePreCallHook for vector_store_ids={ids:?}: {error}"
                );
                tracing::error!("{message}");
                log.diagnostics.push(message);
                return Ok(prompt);
            }
        };
        let context = context_messages(&augmentation.results);
        augmentation.record(&prompt.model, self.failure_mode, log)?;
        let data = scan_request(&prompt.model, &prompt.non_default_params);
        let scanned = self
            .scan_context(&data, context)
            .await
            .map_err(HookError::Guardrail)?;
        prompt.messages = messages_with_context(&prompt.messages, &scanned);
        Ok(prompt)
    }

    async fn augment(
        &mut self,
        prompt: &mut Prompt,
        options: &mut Options,
        log: &mut Log,
    ) -> Result<Option<Augmentation>, VectorToolSelectionError> {
        let Some(registry) = self.registry.as_deref_mut() else {
            return Ok(None);
        };
        let stores = pop_stores_with_fallback(
            registry,
            &mut prompt.non_default_params,
            options.tools.as_mut(),
            self.database,
        )
        .await?;
        if stores.is_empty() {
            return Ok(None);
        }
        let Some(query) =
            extract_query_from_messages(&prompt.messages).filter(|text| !text.is_empty())
        else {
            let message = "No query found in messages for vector store search";
            tracing::debug!("{message}");
            log.diagnostics.push(message.to_owned());
            return Ok(None);
        };
        let search = match &mut self.router {
            Some(router) => &mut **router,
            None => &mut *self.direct,
        };
        let target = Target {
            registry,
            search,
            redactor: self.redactor,
        };
        Ok(Some(target.collect(stores, &query, log).await))
    }

    async fn scan_context(
        &mut self,
        data: &JsonObject,
        context: Vec<ChatMessage>,
    ) -> Result<Vec<ChatMessage>, G::Error> {
        let callbacks = self.guardrails.select(data).await?;
        let mut scanned = Vec::new();
        for message in context {
            let mut messages = vec![message];
            for callback in &callbacks {
                messages = self.guardrails.scan(callback, data, messages).await?;
            }
            scanned.extend(messages);
        }
        Ok(scanned)
    }
}

impl Augmentation {
    fn record<E: Error + 'static>(
        self,
        model: &str,
        mode: Option<&Json>,
        log: &mut Log,
    ) -> Result<(), HookError<E>> {
        if !self.results.is_empty() {
            let results = serde_json::from_value(serde_json::to_value(self.results)?)?;
            log.model_call_details
                .insert(SEARCH_RESULTS.to_owned(), results);
        }
        if self.failures.is_empty() {
            return Ok(());
        }
        let failures = serde_json::from_value(serde_json::to_value(&self.failures)?)?;
        log.model_call_details
            .insert(SEARCH_FAILURES.to_owned(), failures);
        let Some(configured) = mode else {
            return Ok(());
        };
        let policy = configured_failure_mode(configured);
        if let Some(warning) = policy.warning {
            tracing::warn!("{warning}");
            log.diagnostics.push(warning);
        }
        match policy.mode {
            FailureMode::Annotate => Ok(()),
            FailureMode::Error => Err(HookError::Search(Box::new(grounding_error(
                model,
                self.failures,
            )))),
        }
    }
}

fn grounding_error(model: &str, failures: Vec<VectorStoreSearchFailure>) -> VectorStoreSearchError {
    let count = failures.len();
    let detail = failures
        .iter()
        .map(|failure| format!("{}: {}", failure.vector_store_id, failure.error))
        .collect::<Vec<_>>()
        .join("; ");
    VectorStoreSearchError {
        model: model.to_owned(),
        failures,
        status: 400,
        kind: "invalid_request_error",
        param: None,
        code: "vector_store_search_failed",
        message: format!(
            "litellm.BadRequestError: The request could not be grounded in every configured vector store. {count} vector store search(es) failed: {detail}"
        ),
    }
}

mod fixtures;

use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::messages_chat_call::arguments::prepare_completion_arguments;
use betterlite_core::api::messages_chat_call::records::{
    ArgumentsInput, MessagesChatArguments, MessagesChatPolicies, PreparedArguments,
};
use betterlite_core::api::messages_chat_call::seams::InputTranslation;
use betterlite_core::api::messages_chat_tools_schema::tools::ToolNameMapping;
use betterlite_core::api::messages_chat_transform::error::TransformError;
use betterlite_core::api::messages_chat_transform::settings::AdapterSettings;
use betterlite_core::api::messages_reasoning_route::AutoSummary;
use betterlite_core::api::messages_reasoning_route::seams::ReasoningSeams;
use betterlite_models::decisions::Json;
use betterlite_models::model_capability_predicates::CapabilityPredicates;
use betterlite_prompts::arguments::json::Object;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::runtime::{Builder, Runtime};

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

use fixtures::{Declared, Metadata, NoBridge, NoProvider, Unsupported, empty_cost};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    arguments: Arguments,
    #[serde(default)]
    extra_kwargs: IndexMap<String, Json>,
    #[serde(default)]
    logging_object: bool,
    translation: Translation,
}

// the declared Anthropic arguments, in the order and with the defaults the handler declares
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    max_tokens: i64,
    messages: Vec<Json>,
    model: String,
    #[serde(default)]
    metadata: Option<Json>,
    #[serde(default)]
    stop_sequences: Option<Vec<String>>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default)]
    system: Option<Json>,
    #[serde(default)]
    temperature: Option<f64>,
    #[serde(default)]
    thinking: Option<Json>,
    #[serde(default)]
    tool_choice: Option<Json>,
    #[serde(default)]
    tools: Option<Vec<Json>>,
    #[serde(default)]
    top_k: Option<i64>,
    #[serde(default)]
    top_p: Option<f64>,
    #[serde(default)]
    output_format: Option<Json>,
}

// what the scripted adapter answers: the translated request, the mapping, or the null the wrapper raises on
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Translation {
    translated: Option<Object>,
    #[serde(default)]
    tool_name_mapping: ToolNameMapping,
}

impl Arguments {
    fn chat_arguments(&self) -> MessagesChatArguments<'_> {
        MessagesChatArguments {
            max_tokens: self.max_tokens,
            messages: self.messages.as_slice(),
            model: &self.model,
            metadata: self.metadata.as_ref(),
            stop_sequences: self.stop_sequences.as_deref(),
            stream: self.stream,
            system: self.system.as_ref(),
            temperature: self.temperature,
            thinking: self.thinking.as_ref(),
            tool_choice: self.tool_choice.as_ref(),
            tools: self.tools.as_deref(),
            top_k: self.top_k,
            top_p: self.top_p,
            output_format: self.output_format.as_ref(),
        }
    }
}

struct Record {
    request: Object,
    provider: Option<String>,
}

// the adapter-result seam: a case scripts what the translator answers, null included, and the builder sees only that
struct Scripted {
    translated: Option<Object>,
    tool_name_mapping: ToolNameMapping,
    record: Mutex<Option<Record>>,
}

#[async_trait]
impl InputTranslation for Scripted {
    async fn translate<Predicates>(
        &self,
        request: &mut Object,
        settings: &AdapterSettings<'_>,
        _predicates: &mut Predicates,
    ) -> Result<Option<(Object, ToolNameMapping)>, TransformError>
    where
        Predicates: CapabilityPredicates + Send,
    {
        let record = Record {
            request: request.clone(),
            provider: settings.custom_llm_provider.map(str::to_owned),
        };
        *self.record.lock().unwrap_or_else(PoisonError::into_inner) = Some(record);
        Ok(self
            .translated
            .clone()
            .map(|translated| (translated, self.tool_name_mapping.clone())))
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure("RuntimeError", error.to_string()))?;
        answer(input, &runtime)
    }
}

fn answer(input: &Input, runtime: &Runtime) -> HelperResult {
    let translation = Scripted {
        translated: input.translation.translated.clone(),
        tool_name_mapping: input.translation.tool_name_mapping.clone(),
        record: Mutex::new(None),
    };
    let declared = Declared;
    let metadata = Metadata {
        cost: empty_cost()?,
    };
    let provider = NoProvider;
    let bridge = NoBridge;
    let policies = compose_policies(&declared, &metadata, &provider, &bridge);
    let prepared = prepare(input, &translation, &policies, runtime)?;
    let record = translation
        .record
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .ok_or_else(|| {
            failure(
                "RuntimeError",
                "the translation seam was not reached".to_owned(),
            )
        })?;
    answer_value(&record, &prepared)
}

fn compose_policies<'seams>(
    declared: &'seams Declared,
    metadata: &'seams Metadata,
    provider: &'seams NoProvider,
    bridge: &'seams NoBridge,
) -> MessagesChatPolicies<'seams> {
    MessagesChatPolicies {
        settings: AdapterSettings::new(declared),
        summary: AutoSummary {
            global: false,
            environment: None,
        },
        reasoning: ReasoningSeams {
            provider,
            metadata,
            bridge,
        },
    }
}

fn prepare(
    input: &Input,
    translation: &Scripted,
    policies: &MessagesChatPolicies<'_>,
    runtime: &Runtime,
) -> Result<PreparedArguments, Box<HelperError>> {
    runtime
        .block_on(prepare_completion_arguments(
            &ArgumentsInput {
                arguments: input.arguments.chat_arguments(),
                extras: &input.extra_kwargs,
                logging_object: input.logging_object,
            },
            translation,
            policies,
            &mut Unsupported,
        ))
        .map_err(|error| failure("ValueError", error.to_string()))
}

fn answer_value(record: &Record, prepared: &PreparedArguments) -> HelperResult {
    let request = value(&record.request)?;
    let kwargs = value(&prepared.kwargs)?;
    let tool_name_mapping = value(&prepared.tool_name_mapping)?;
    let provider = record.provider.as_deref();
    let logging = match &prepared.logging {
        Some(update) => Some(value(update)?),
        None => None,
    };
    Ok(json!({
        "request": request,
        "translation_provider": provider,
        "kwargs": kwargs,
        "tool_name_mapping": tool_name_mapping,
        "logging": logging,
    }))
}

fn value<T>(answer: &T) -> Result<serde_json::Value, Box<HelperError>>
where
    T: Serialize,
{
    serde_json::to_value(answer).map_err(|error| failure("SerializationError", error.to_string()))
}

// a case compares the error's class, status and fields; the translation refusal carries no status
fn failure(class: &str, message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: class.to_owned(),
        status: None,
        error_type: Some(None),
        param: Some(None),
        code: Some(None),
        message,
    })
}

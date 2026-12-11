pub mod defaults;
pub mod error;
pub mod families;
mod tests;

use crate::aws_endpoints::provider::{BedrockInvokeProvider as Provider, invoke_provider};
use crate::aws_settings::AUTHENTICATION_PARAMS;
use crate::invoke_primitives::prompt::{
    ConvertedPrompt, CustomPromptEntry, PromptConversion, convert_messages_to_prompt,
};
use crate::legacy_models::constructors::apply;
use crate::legacy_models::family::{ClassAttribute, ClassAttributes, Family, LegacyConfig};
use betterlite_config::sections::bedrock_legacy_models::families::Resolved;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::builtin::Message;
use betterlite_prompts::factory::PromptFactory;
use chrono::{DateTime, Utc};
use defaults::CohereDefaults;
use error::PreparationError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const CLAUDE_TWO_MAX_TOKENS: i64 = 4096;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Call {
    pub model: String,
    pub messages: Vec<Message>,
    pub optional_params: Object,
    pub litellm_params: Object,
    pub headers: BTreeMap<String, String>,
}

pub struct Prepared {
    pub provider: Option<Provider>,
    pub prompt: ConvertedPrompt,
    pub inference: Object,
    pub stream: bool,
}

// The setup LiteLLM runs before every family branch: the two pops, the alias read and the unused conversion.
pub async fn prepare(
    call: &mut Call,
    prompts: &PromptFactory,
    now: DateTime<Utc>,
) -> Result<Prepared, PreparationError> {
    let stream = matches!(
        call.optional_params.shift_remove("stream"),
        Some(Json::Bool(true))
    );
    let custom = call.litellm_params.shift_remove("custom_prompt_dict");
    let templates: BTreeMap<String, CustomPromptEntry> = match custom {
        Some(value) if value.is_truthy() => {
            let encoded = serde_json::to_string(&value)?;
            serde_json::from_str(&encoded)?
        }
        Some(_) | None => BTreeMap::new(),
    };
    let alias: Option<String> = match call.litellm_params.get("hf_model_name") {
        None => None,
        Some(value) => {
            let encoded = serde_json::to_string(value)?;
            serde_json::from_str(&encoded)?
        }
    };
    let provider = invoke_provider(&call.model);
    let prompt = convert_messages_to_prompt(PromptConversion {
        model: alias.as_deref().unwrap_or(&call.model),
        messages: &call.messages,
        provider,
        custom_prompt_dict: &templates,
        prompts,
        now,
    })
    .await?;
    let inference = call
        .optional_params
        .iter()
        .filter(|(key, _value)| !AUTHENTICATION_PARAMS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Ok(Prepared {
        provider,
        prompt,
        inference,
        stream,
    })
}

// The classic families build their body here; a family branch returns None and keeps the original request.
pub fn classic_body(
    call: &Call,
    mut prepared: Prepared,
    defaults: &Resolved,
    cohere: &CohereDefaults,
) -> Result<Option<Object>, PreparationError> {
    let command =
        prepared.provider == Some(Provider::Cohere) && call.model.starts_with("cohere.command-r");
    let attributes = match prepared.provider {
        Some(Provider::Cohere) if command => cohere.get_config(),
        Some(Provider::Cohere) => classic_defaults(Family::Cohere, &defaults.cohere)?,
        Some(Provider::Ai21) => classic_defaults(Family::Ai21, &defaults.ai21)?,
        Some(Provider::Mistral) => classic_defaults(Family::Mistral, &defaults.mistral)?,
        Some(Provider::Amazon) => classic_defaults(Family::Titan, &defaults.titan)?,
        Some(Provider::Meta | Provider::Llama | Provider::DeepseekR1) => {
            classic_defaults(Family::Llama, &defaults.llama)?
        }
        Some(Provider::Anthropic | Provider::Nova | Provider::Twelvelabs | Provider::Openai) => {
            return Ok(None);
        }
        Some(Provider::Qwen2 | Provider::Qwen3 | Provider::Stability | Provider::Moonshot)
        | None => return Err(PreparationError::unknown(prepared.provider, &call.model)?),
    };
    for (name, value) in attributes {
        if let ClassAttribute::Value(value) = value {
            let encoded = serde_json::to_string(&value)?;
            prepared
                .inference
                .entry(name)
                .or_insert(serde_json::from_str(&encoded)?);
        }
    }
    Ok(Some(assemble(call, prepared)?))
}

fn classic_defaults<T>(family: Family, values: &T) -> Result<ClassAttributes, PreparationError>
where
    T: Serialize,
{
    let mut config = LegacyConfig::new(family, CLAUDE_TWO_MAX_TOKENS);
    apply(&mut config.attributes, values)?;
    Ok(config.get_config())
}

// The five shapes the pinned module assembles once the defaults are folded into inference_params.
fn assemble(call: &Call, prepared: Prepared) -> Result<Object, PreparationError> {
    let Prepared {
        provider,
        prompt,
        inference,
        stream,
    } = prepared;
    if provider == Some(Provider::Amazon) {
        return Ok(Object::from([
            ("inputText".to_owned(), Json::Text(prompt.prompt)),
            ("textGenerationConfig".to_owned(), Json::Object(inference)),
        ]));
    }
    let command = provider == Some(Provider::Cohere) && call.model.starts_with("cohere.command-r");
    let key = if command { "message" } else { "prompt" };
    let mut body = Object::from([(key.to_owned(), Json::Text(prompt.prompt))]);
    body.extend(inference);
    if command {
        if let Some(history) = prompt.chat_history {
            let encoded = serde_json::to_string(&history)?;
            body.insert("chat_history".to_owned(), serde_json::from_str(&encoded)?);
        }
    } else if provider == Some(Provider::Cohere) && stream {
        body.insert("stream".to_owned(), Json::Bool(true));
    }
    Ok(body)
}

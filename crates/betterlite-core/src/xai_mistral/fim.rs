use super::{Failure, SecretString, Settings, transcode};
use betterlite_openai::codestral_records::options::map_params;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_request::{CUSTOM_PROMPT_PARAMS, CompletionRequest};
use betterlite_prompts::factory::custom::{CustomPromptTemplate, RoleTemplate};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;

pub fn options(input: &CompletionRequest) -> Result<Object, Failure> {
    let fields: Object = transcode(input).map_err(|error| Failure::internal(&error.to_string()))?;
    let mut params = Object::new();
    map_params(&fields.into_iter().collect::<Vec<_>>(), &mut params);
    for name in ["api_base", "base_url"] {
        if let Some(value) = input.passthrough.get(name) {
            params.insert(name.to_owned(), value.clone());
        }
    }
    Ok(params)
}

const DEFAULT_ENDPOINT: &str = "https://codestral.mistral.ai/v1/fim/completions";
const CODESTRAL_API_KEY: &str = "CODESTRAL_API_KEY";

// what the FIM leaf reads beside the call: litellm's module settings and the live reader for CODESTRAL_API_KEY
#[derive(Clone, Copy)]
pub struct FimSources<'call> {
    pub settings: &'call Settings,
    pub secrets: &'call LiveSecrets,
}

pub fn fim_target(explicit: Option<&str>, options: &mut Object, settings: &Settings) -> String {
    let mut take = |name: &str| options.remove(name)?.as_str().map(str::to_owned);
    explicit
        .map(str::to_owned)
        .or_else(|| take("api_base"))
        .or_else(|| take("base_url"))
        .or_else(|| settings.global_base.clone())
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned())
}

// main.py's key chain: the passed key, litellm.api_key, then get_secret("CODESTRAL_API_KEY"), asked only when both are unset or empty
pub async fn fim_key(
    passed: Option<&SecretString>,
    sources: FimSources<'_>,
) -> Result<Option<SecretString>, Failure> {
    let held = [passed, sources.settings.api_key.as_ref()]
        .into_iter()
        .flatten()
        .find(|key| !key.expose_secret().is_empty());
    if let Some(key) = held {
        return Ok(Some(key.clone()));
    }
    sources
        .secrets
        .secret_text(CODESTRAL_API_KEY)
        .await
        .map_err(|error| Failure::internal(&error.to_string()))
}

use url::Url;

pub fn validate_origin(
    url: &str,
    explicit: Option<&str>,
    settings: &Settings,
) -> Result<(), Failure> {
    let trusted = explicit
        .or(settings.global_base.as_deref())
        .unwrap_or(DEFAULT_ENDPOINT);
    let selected = Url::parse(url).map_err(|error| Failure::new(400, None, error.to_string()))?;
    let configured =
        Url::parse(trusted).map_err(|error| Failure::new(400, None, error.to_string()))?;
    if selected == configured {
        Ok(())
    } else {
        Err(Failure::new(
            400,
            None,
            "Codestral FIM URL must match the configured endpoint".to_owned(),
        ))
    }
}

// completion() builds one template from the five prompt kwargs and leaves out the key it never received
pub fn custom_prompts(
    input: &CompletionRequest,
    model: &str,
) -> Result<BTreeMap<String, CustomPromptTemplate>, Failure> {
    if !CUSTOM_PROMPT_PARAMS
        .iter()
        .any(|name| input.passthrough.contains_key(*name))
    {
        return Ok(BTreeMap::new());
    }
    let initial = prompt_setting::<String>(input, "initial_prompt_value", "a string")?;
    let final_value = prompt_setting::<String>(input, "final_prompt_value", "a string")?;
    let roles = prompt_setting::<BTreeMap<String, RoleTemplate>>(input, "roles", "a role map")?;
    let template = CustomPromptTemplate {
        roles,
        initial_prompt_value: initial,
        final_prompt_value: final_value,
        bos_token: String::new(),
        eos_token: String::new(),
    };
    Ok(BTreeMap::from([(model.to_owned(), template)]))
}

fn prompt_setting<T>(input: &CompletionRequest, name: &str, expected: &str) -> Result<T, Failure>
where
    T: DeserializeOwned,
{
    let Some(value) = input.passthrough.get(name) else {
        return Err(Failure::new(
            400,
            None,
            format!("the Codestral custom prompt template needs {name}"),
        ));
    };
    serde_json::from_value::<T>(value.clone()).map_err(|source| {
        Failure::new(
            400,
            None,
            format!("the {name} custom prompt setting is not {expected}: {source}"),
        )
    })
}

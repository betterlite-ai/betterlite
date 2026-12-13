use super::{Failure, SecretString, Settings, transcode};
use betterlite_openai::codestral_records::options::map_params;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_request::{CUSTOM_PROMPT_PARAMS, CompletionRequest};
use betterlite_prompts::factory::custom::{CustomPromptTemplate, RoleTemplate};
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

pub fn fim_target(
    explicit: Option<&str>,
    key: Option<&SecretString>,
    options: &mut Object,
    settings: &Settings,
) -> (String, Option<SecretString>) {
    let mut take = |name: &str| options.remove(name)?.as_str().map(str::to_owned);
    let url = explicit
        .map(str::to_owned)
        .or_else(|| take("api_base"))
        .or_else(|| take("base_url"))
        .or_else(|| settings.global_base.clone())
        .unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned());
    (url, key.or(settings.fim_key.as_ref()).cloned())
}

use betterlite_http::url_policy::origin::assert_same_origin;

pub fn validate_origin(
    url: &str,
    explicit: Option<&str>,
    settings: &Settings,
) -> Result<(), Failure> {
    let trusted = explicit
        .or(settings.global_base.as_deref())
        .unwrap_or(DEFAULT_ENDPOINT);
    assert_same_origin(url, trusted)
        .map(|_| ())
        .map_err(|error| Failure::new(400, None, error.to_string()))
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
    let Some(initial) = input.passthrough.get("initial_prompt_value") else {
        return Err(Failure::new(
            400,
            None,
            String::from("the Codestral custom prompt template needs initial_prompt_value"),
        ));
    };
    let initial = serde_json::from_value::<String>(initial.clone()).map_err(|source| {
        Failure::new(
            400,
            None,
            format!("the initial_prompt_value custom prompt setting is not a string: {source}"),
        )
    })?;
    let Some(final_value) = input.passthrough.get("final_prompt_value") else {
        return Err(Failure::new(
            400,
            None,
            String::from("the Codestral custom prompt template needs final_prompt_value"),
        ));
    };
    let final_value = serde_json::from_value::<String>(final_value.clone()).map_err(|source| {
        Failure::new(
            400,
            None,
            format!("the final_prompt_value custom prompt setting is not a string: {source}"),
        )
    })?;
    let Some(roles) = input.passthrough.get("roles") else {
        return Err(Failure::new(
            400,
            None,
            String::from("the Codestral custom prompt template needs roles"),
        ));
    };
    let roles = serde_json::from_value::<BTreeMap<String, RoleTemplate>>(roles.clone()).map_err(
        |source| {
            Failure::new(
                400,
                None,
                format!("the roles custom prompt setting is not a role map: {source}"),
            )
        },
    )?;
    let template = CustomPromptTemplate {
        roles,
        initial_prompt_value: initial,
        final_prompt_value: final_value,
        bos_token: String::new(),
        eos_token: String::new(),
    };
    Ok(BTreeMap::from([(model.to_owned(), template)]))
}

use super::{Failure, Object, SecretString, Settings, transcode};
use betterlite_openai::codestral_records::options::map_params;
use betterlite_openai::text_completion_request::CompletionRequest;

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

pub fn proxy_target(
    explicit: Option<&str>,
    key: Option<&SecretString>,
    params: &mut Object,
    settings: &Settings,
) -> Result<(String, Option<SecretString>), Failure> {
    let (url, credential) = fim_target(explicit, key, params, settings);
    let trusted = explicit
        .or(settings.global_base.as_deref())
        .unwrap_or(DEFAULT_ENDPOINT);
    assert_same_origin(&url, trusted)
        .map_err(|error| Failure::new(400, None, error.to_string()))?;
    Ok((url, credential))
}

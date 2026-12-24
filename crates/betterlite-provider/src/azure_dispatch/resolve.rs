use super::call::{Composition, Credentials, Operation, Resolved};
use super::error::AzureProviderError;
use betterlite_config::loader::EnvironmentLookup as _;
use betterlite_config::sections::azure_endpoints::AZURE_DEFAULT_API_VERSION;
use betterlite_context::chat_config_selection::azure::is_o_series_model;
use betterlite_prompts::arguments::json::{Json, Object};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use serde::de::DeserializeOwned;
pub(crate) const DEFAULT_API_TYPE: &str = "azure";
// the names each `or` chain of main.py ends on, in the order it reads them
pub(crate) const API_TYPE: &[&str] = &["AZURE_API_TYPE"];
pub(crate) const API_BASE: &[&str] = &["AZURE_API_BASE"];
pub(crate) const API_VERSION: &[&str] = &["AZURE_API_VERSION"];
pub(crate) const CHAT_KEYS: &[&str] = &["AZURE_OPENAI_API_KEY", "AZURE_API_KEY"];
pub(crate) const EMBEDDING_KEYS: &[&str] = &["AZURE_API_KEY"];
pub(crate) const AD_TOKEN: &[&str] = &["AZURE_AD_TOKEN"];
pub(crate) fn convert<A, B>(value: &A) -> Result<B, AzureProviderError>
where
    A: Serialize + ?Sized,
    B: DeserializeOwned,
{
    let text =
        serde_json::to_string(value).map_err(|source| AzureProviderError::Encode { source })?;
    serde_json::from_str(&text).map_err(|source| AzureProviderError::Encode { source })
}
fn filled_secret(secret: Option<&SecretString>) -> Option<SecretString> {
    secret
        .filter(|text| !text.expose_secret().is_empty())
        .cloned()
}
fn take_extra_body(
    credentials: &mut Credentials,
) -> Result<(Object, Option<String>), AzureProviderError> {
    let Some(body) = credentials.extra_body.take() else {
        return Ok((Object::new(), None));
    };
    let Json::Object(mut fields) = body else {
        return Err(AzureProviderError::ExtraBodyNotAnObject);
    };
    let token = match fields.shift_remove("azure_ad_token") {
        None | Some(Json::Null) => None,
        Some(Json::Text(text)) => Some(text).filter(|value| !value.is_empty()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(AzureProviderError::ExtraBodyToken);
        }
    };
    Ok((fields, token))
}
// embeddings hand kwargs.extra_body straight to the SDK, which merges it into the request body
fn embedding_extra_body(credentials: &mut Credentials) -> Result<Object, AzureProviderError> {
    match credentials.extra_body.take() {
        None | Some(Json::Null) => Ok(Object::new()),
        Some(Json::Object(fields)) => Ok(fields),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            Err(AzureProviderError::ExtraBodyNotAnObject)
        }
    }
}
// the merged body and the token that ranks before AZURE_AD_TOKEN: extra_body's on chat and text, the call's own on an embedding
fn split_extra_body(
    credentials: &mut Credentials,
    operation: Operation,
) -> Result<(Object, Option<SecretString>), AzureProviderError> {
    match operation {
        Operation::Embedding => Ok((
            embedding_extra_body(credentials)?,
            filled_secret(credentials.azure_ad_token.as_ref()),
        )),
        Operation::Chat | Operation::Text => {
            let (fields, token) = take_extra_body(credentials)?;
            Ok((fields, token.map(SecretString::from)))
        }
    }
}
// an explicit value, then the module globals, where an empty one counts as unset
fn given(explicit: Option<&str>, global: Option<&str>) -> Option<String> {
    explicit
        .filter(|text| !text.is_empty())
        .or_else(|| global.filter(|text| !text.is_empty()))
        .map(str::to_owned)
}
struct Ranks<'composition, 'credentials> {
    composition: &'composition Composition,
    credentials: &'credentials Credentials,
    operation: Operation,
}
impl Ranks<'_, '_> {
    fn given_base(&self) -> Option<String> {
        given(
            self.credentials.api_base.as_deref(),
            self.composition.globals.api_base.as_deref(),
        )
    }
    fn given_version(&self) -> Option<String> {
        given(
            self.credentials.api_version.as_deref(),
            self.composition.globals.api_version.as_deref(),
        )
    }
    fn given_key(&self) -> Option<SecretString> {
        let globals = &self.composition.globals;
        filled_secret(self.credentials.api_key.as_ref())
            .or_else(|| filled_secret(globals.api_key.as_ref()))
            .or_else(|| filled_secret(globals.azure_key.as_ref()))
    }
    // the embedding branch never reads AZURE_OPENAI_API_KEY
    const fn key_names(&self) -> &'static [&'static str] {
        match self.operation {
            Operation::Embedding => EMBEDDING_KEYS,
            Operation::Chat | Operation::Text => CHAT_KEYS,
        }
    }
    // the environment step keeps an empty base or version, as get_secret_str does
    fn api_base(&self) -> Option<String> {
        self.given_base().or_else(|| {
            API_BASE
                .iter()
                .find_map(|name| self.composition.environment.lookup(name))
        })
    }
    fn api_version(&self) -> Option<String> {
        self.given_version().or_else(|| {
            API_VERSION
                .iter()
                .find_map(|name| self.composition.environment.lookup(name))
        })
    }
    fn api_key(&self) -> Option<SecretString> {
        self.given_key().or_else(|| {
            self.key_names()
                .iter()
                .find_map(|name| self.composition.secret(name))
        })
    }
    // the text and embedding branches own a missing-base failure; chat lets the URL builder refuse it
    fn bases(
        &self,
        default_api_version: &str,
    ) -> Result<(Option<String>, Option<String>), AzureProviderError> {
        let api_base = self.api_base();
        let api_version = self.api_version();
        match self.operation {
            Operation::Text => Ok((
                Some(api_base.ok_or(AzureProviderError::MissingTextApiBase)?),
                api_version,
            )),
            Operation::Embedding => Ok((
                Some(api_base.ok_or(AzureProviderError::MissingEmbeddingApiBase)?),
                Some(defaulted(api_version, default_api_version)),
            )),
            Operation::Chat => Ok((api_base, Some(defaulted(api_version, default_api_version)))),
        }
    }
    // AZURE_API_TYPE names the api type, and an unset or empty value keeps the module default; embeddings never read it
    fn api_type(&self) -> String {
        let named = match self.operation {
            Operation::Embedding => None,
            Operation::Chat | Operation::Text => API_TYPE.iter().find_map(|name| {
                self.composition
                    .environment
                    .lookup(name)
                    .filter(|kind| !kind.is_empty())
            }),
        };
        named.unwrap_or_else(|| DEFAULT_API_TYPE.to_owned())
    }
}
// chat and embeddings end their version chain with the module default, so an empty one falls through
fn defaulted(api_version: Option<String>, default_api_version: &str) -> String {
    api_version
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| default_api_version.to_owned())
}
// the chains main.py reaches for this call, in its order: a name behind a given value is never read
pub(crate) fn environment_reads(
    composition: &Composition,
    credentials: &Credentials,
    operation: Operation,
) -> Result<Vec<&'static [&'static str]>, AzureProviderError> {
    let (_, given_token) = split_extra_body(&mut credentials.clone(), operation)?;
    let ranks = Ranks {
        composition,
        credentials,
        operation,
    };
    let token = given_token.is_none().then_some(AD_TOKEN);
    let key = ranks.given_key().is_none().then(|| ranks.key_names());
    let (kind, earlier, later) = match operation {
        Operation::Embedding => (None, token, key),
        Operation::Chat | Operation::Text => (Some(API_TYPE), key, token),
    };
    let base = ranks.given_base().is_none().then_some(API_BASE);
    let version = ranks.given_version().is_none().then_some(API_VERSION);
    Ok([kind, base, version, earlier, later]
        .into_iter()
        .flatten()
        .collect())
}
pub(crate) fn resolve(
    composition: &Composition,
    mut credentials: Credentials,
    operation: Operation,
    detection_model: Option<&str>,
) -> Result<Resolved, AzureProviderError> {
    let default_api_version = composition
        .globals
        .azure_default_api_version
        .clone()
        .unwrap_or_else(|| AZURE_DEFAULT_API_VERSION.to_owned());
    let (extra_body, given_token) = split_extra_body(&mut credentials, operation)?;
    let ranks = Ranks {
        composition,
        credentials: &credentials,
        operation,
    };
    let (api_base, api_version) = ranks.bases(&default_api_version)?;
    let max_retries = (operation == Operation::Chat)
        .then(|| credentials.max_retries.clone())
        .flatten();
    Ok(Resolved {
        api_base,
        api_version,
        api_key: ranks.api_key(),
        api_type: ranks.api_type(),
        auth_token: filled_secret(credentials.azure_ad_token.as_ref()),
        azure_ad_token: given_token
            .or_else(|| AD_TOKEN.iter().find_map(|name| composition.secret(name))),
        headers: credentials.headers.clone(),
        extra_headers: credentials.extra_headers.clone(),
        globals_headers: composition
            .globals
            .headers
            .clone()
            .filter(|map| !map.is_empty()),
        max_retries,
        extra_body,
        default_api_version,
        o_series: detection_model.is_some_and(is_o_series_model),
    })
}
pub(crate) fn merge_defaults<T>(
    optional: &mut Object,
    defaults: &T,
) -> Result<(), AzureProviderError>
where
    T: Serialize + ?Sized,
{
    let values: Object = convert(defaults)?;
    for (name, value) in values {
        if value != Json::Null && !optional.contains_key(&name) {
            optional.insert(name, value);
        }
    }
    Ok(())
}

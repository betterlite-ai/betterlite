use super::error::SkillCallError;
use betterlite_core::api::skills::get_delete::call::{DEFAULT_SKILLS_PROVIDER, SkillsCallParams};
use betterlite_models::decisions::Json;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::{Deserialize, de::DeserializeOwned};
use serde_path_to_error::Segment;
use std::time::Duration;
pub(super) type JsonMap = IndexMap<String, Json>;
pub(super) type TextMap = IndexMap<String, String>;
pub(super) type Bound<T> = Result<T, SkillCallError>;
pub(super) trait Bind: DeserializeOwned {
    fn fill(&mut self, fallback: &str) -> Bound<()>;
}
macro_rules! arguments {
    ($name:ident { $($extra:tt)* }) => {
        #[derive(Deserialize)]
        pub(super) struct $name {
            custom_llm_provider: Option<String>,
            extra_headers: Option<TextMap>,
            extra_query: Option<JsonMap>,
            timeout: Option<f64>,
            $($extra)*
            #[serde(flatten)]
            pub(super) kwargs: JsonMap,
            #[serde(skip)]
            pub(super) params: SkillsCallParams,
        }
        impl Bind for $name {
            fn fill(&mut self, fallback: &str) -> Bound<()> {
                let provider = self
                    .custom_llm_provider
                    .take()
                    .unwrap_or_else(|| fallback.to_owned());
                let headers = self.extra_headers.take();
                let query = self.extra_query.take();
                self.params = params(&provider, headers, query, self.timeout, &self.kwargs)?;
                Ok(())
            }
        }
    };
}
arguments!(CreateArguments {
    pub(super) display_title: Option<String>,
    pub(super) extra_body: Option<JsonMap>,
    pub(super) files: Option<Vec<Json>>,
    pub(super) litellm_call_id: Option<String>,
});
arguments!(ListArguments {
    pub(super) limit: Option<i64>,
    pub(super) page: Option<String>,
    pub(super) source: Option<String>,
    pub(super) after_id: Option<String>,
    pub(super) before_id: Option<String>,
    pub(super) litellm_call_id: Option<String>,
});
arguments!(SkillArguments {
    pub(super) skill_id: Option<String>,
    pub(super) litellm_call_id: Option<String>,
});
pub(super) fn bind<T>(arguments: JsonMap) -> Bound<T>
where
    T: Bind,
{
    let fallback = raw_provider(&arguments);
    let text = serde_json::to_string(&Json::Object(arguments))
        .map_err(|error| SkillCallError::internal(error.to_string()))?;
    let mut bound: T = decode(&text, &fallback)?;
    bound.fill(&fallback)?;
    Ok(bound)
}
fn raw_provider(arguments: &JsonMap) -> String {
    if let Some(Json::Text(name)) = arguments.get("custom_llm_provider") {
        return name.clone();
    }
    DEFAULT_SKILLS_PROVIDER.to_owned()
}
fn decode<T>(text: &str, provider: &str) -> Bound<T>
where
    T: DeserializeOwned,
{
    let mut decoder = serde_json::Deserializer::from_str(text);
    serde_path_to_error::deserialize(&mut decoder).map_err(|error| {
        let name = error
            .path()
            .iter()
            .find_map(|segment| match segment {
                Segment::Map { key } => Some(key.as_str()),
                Segment::Seq { .. } | Segment::Enum { .. } | Segment::Unknown => None,
            })
            .unwrap_or("request");
        SkillCallError::field(provider, name)
    })
}
fn params(
    provider: &str,
    extra_headers: Option<TextMap>,
    extra_query: Option<JsonMap>,
    timeout: Option<f64>,
    kwargs: &JsonMap,
) -> Bound<SkillsCallParams> {
    Ok(SkillsCallParams {
        api_key: text_field(kwargs, "api_key", provider)?.map(SecretString::from),
        api_base: text_field(kwargs, "api_base", provider)?,
        extra_headers: header_map(extra_headers, provider)?,
        extra_query,
        timeout: timeout
            .map(Duration::try_from_secs_f64)
            .transpose()
            .map_err(|_error| SkillCallError::field(provider, "timeout"))?,
        custom_llm_provider: Some(provider.to_owned()),
    })
}
fn text_field(kwargs: &JsonMap, name: &str, provider: &str) -> Bound<Option<String>> {
    match kwargs.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(SkillCallError::field(provider, name))
        }
    }
}
fn header_map(fields: Option<TextMap>, provider: &str) -> Bound<HeaderMap> {
    let mut values = HeaderMap::new();
    for (name, value) in fields.into_iter().flatten() {
        let field = HeaderName::try_from(name.as_str())
            .map_err(|_error| SkillCallError::field(provider, "extra_headers"))?;
        let entry = HeaderValue::from_str(&value)
            .map_err(|_error| SkillCallError::field(provider, "extra_headers"))?;
        values.append(field, entry);
    }
    Ok(values)
}

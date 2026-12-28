use std::slice;
use std::sync::Arc;
use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::text_headers;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::resolution::{CatalogTables, ProviderIdentity};
use betterlite_models::source::CatalogStore;
use betterlite_openai::compatible_embedding::error::EmbeddingError;
use betterlite_openai::compatible_embedding::{EmbeddingPlan, Mode, request_body, send_embedding};
use betterlite_openai::compatible_wire::{EndpointType, validate_environment};
use betterlite_openai::openai_base_config::Headers;
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::azure_dispatch::{call, compose};
use betterlite_provider::ollama_generate::config::DEFAULT_API_BASE;
use betterlite_provider::ollama_generate::embed::{embed_url, transform_embedding_request};
use betterlite_router::semantic_embeddings::EmbeddingRequest;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;

use super::build::Options;
use super::embedder::{CallError, Reply, Vector};

pub(super) struct Providers {
    tables: CatalogTables,
    client: ProxiedClient,
    base: String,
    key: Option<SecretString>,
    org: Option<String>,
    azure: call::Composition,
    global_base: Option<String>,
    ollama_base: String,
    encoding: Option<String>,
}

#[derive(Deserialize)]
struct Params {
    model: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    api_version: Option<String>,
    azure_ad_token: Option<SecretString>,
    encoding_format: Option<String>,
    dimensions: Option<u32>,
    user: Option<String>,
    headers: Option<Headers>,
    extra_headers: Option<Headers>,
    custom_llm_provider: Option<String>,
}

#[derive(Deserialize)]
struct OllamaReply {
    embeddings: Vec<Vec<f64>>,
}

impl Providers {
    pub(super) fn new(options: &Options<'_>) -> Self {
        let deps = options.deps;
        let sdk = &deps.sdk;
        let base = sdk
            .api_base
            .clone()
            .or_else(|| options.env("OPENAI_BASE_URL"))
            .or_else(|| options.env("OPENAI_API_BASE"))
            .unwrap_or_else(|| "https://api.openai.com/v1".to_owned());
        let key = sdk
            .api_key
            .clone()
            .or_else(|| sdk.openai_key.clone())
            .or_else(|| options.env("OPENAI_API_KEY").map(SecretString::from));
        let org = sdk
            .organization
            .clone()
            .or_else(|| sdk.openai_organization.clone());
        let mut azure = call::Composition::from_environment(deps.env.clone());
        azure.globals.api_key = sdk.api_key.clone();
        azure.globals.azure_key = sdk.azure_key.clone();
        azure.globals.api_base = sdk.api_base.clone();
        azure.globals.api_version = sdk.api_version.clone();
        Self {
            tables: CatalogTables::new(Arc::new(CatalogStore::bundled())),
            client: deps.client.clone(),
            base,
            key,
            org,
            azure,
            global_base: sdk.api_base.clone(),
            ollama_base: options
                .env("OLLAMA_API_BASE")
                .unwrap_or_else(|| DEFAULT_API_BASE.to_owned()),
            encoding: options.env("LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT"),
        }
    }

    pub(super) async fn embed(
        &self,
        request: &EmbeddingRequest,
        params: Extra,
    ) -> Result<Reply, CallError> {
        let options: Params = serde_json::from_value(serde_json::to_value(params)?)?;
        let name = options.model.as_deref().unwrap_or(&request.model);
        let snapshot = self.tables.model_cost.load();
        let inferred = inferred_provider(name, &self.tables.context(&snapshot));
        let fallback = inferred.as_ref().map_or("", ProviderIdentity::slug);
        let (prefix, model) = name.split_once('/').unwrap_or((fallback, name));
        let provider = options.custom_llm_provider.as_deref().unwrap_or(prefix);
        let input = Json::Text(request.input.clone());
        let (url, mut headers, data) = match provider {
            "azure" => self.azure(&options, model, request)?,
            "ollama" => {
                let endpoint = self.ollama_url(options.api_base.as_deref());
                let prompts = slice::from_ref(&request.input);
                let body = transform_embedding_request(model, prompts, &Object::new())
                    .map_err(Box::new)?;
                let fields = serde_json::from_value(serde_json::to_value(body)?)?;
                (endpoint, Headers::new(), fields)
            }
            "openai" => self.openai(&options, model, &input)?,
            other => return Err(CallError::Unsupported(other.to_owned())),
        };
        headers.extend(options.headers.unwrap_or_default());
        headers.extend(options.extra_headers.unwrap_or_default());
        let plan = EmbeddingPlan {
            url,
            headers,
            data,
            input,
            timeout: Duration::try_from_secs_f64(request.timeout)?,
            mode: Mode::Async,
        };
        let sent = send_embedding(&self.client, &plan).await;
        let value = serde_json::to_value(sent.map_err(Box::new)?)?;
        if provider == "ollama" {
            let reply: OllamaReply = serde_json::from_value(value)?;
            let vectors = reply.embeddings.into_iter();
            let data = vectors.map(|embedding| Vector { embedding }).collect();
            return Ok(Reply { data });
        }
        Ok(serde_json::from_value(value)?)
    }

    fn openai(
        &self,
        params: &Params,
        model: &str,
        input: &Json,
    ) -> Result<(String, Headers, Extra), CallError> {
        let base = self.base.trim_end_matches('/');
        let endpoint = params.api_base.as_deref().unwrap_or(base);
        let target = endpoint.trim_end_matches('/');
        let fallback = self.key.as_ref().filter(|_key| target == base);
        let key = params.api_key.as_ref().or(fallback);
        let (url, mut headers) =
            validate_environment(key, Some(target), EndpointType::Embeddings, None, false)
                .map_err(|error| Box::new(EmbeddingError::from(error)))?;
        if let Some(org) = &self.org {
            headers.insert("OpenAI-Organization".to_owned(), org.clone());
        }
        let mut extra = serde_json::from_value::<Extra>(
            json!({"dimensions":params.dimensions,"user":params.user}),
        )?;
        if let Some(format) = params.encoding_format.as_ref().or(self.encoding.as_ref())
            && !format.trim().eq_ignore_ascii_case("none")
        {
            extra.insert("encoding_format".to_owned(), Json::Text(format.clone()));
        }
        Ok((url, headers, request_body(model.to_owned(), input, extra)))
    }

    fn ollama_url(&self, deployment: Option<&str>) -> String {
        let base = self
            .global_base
            .as_deref()
            .or(deployment)
            .unwrap_or(&self.ollama_base);
        embed_url(base)
    }

    fn azure(
        &self,
        params: &Params,
        model: &str,
        request: &EmbeddingRequest,
    ) -> Result<(String, Headers, Extra), CallError> {
        let defaults = call::Credentials::default();
        let credentials = call::Credentials {
            api_base: params.api_base.clone(),
            api_key: params.api_key.clone(),
            api_version: params.api_version.clone(),
            azure_ad_token: params.azure_ad_token.clone(),
            ..defaults
        };
        let embedding = call::EmbeddingCall {
            model: model.to_owned(),
            request: serde_json::from_value(
                json!({"input":request.input, "encoding_format":params.encoding_format,
                    "dimensions":params.dimensions, "user":params.user}),
            )?,
            credentials,
        };
        let http = compose::prepare(&self.azure, call::Request::Embedding(Box::new(embedding)))
            .map_err(Box::new)?
            .http;
        Ok((
            http.url.to_string(),
            text_headers(&http.headers),
            serde_json::from_slice(&http.body)?,
        ))
    }
}

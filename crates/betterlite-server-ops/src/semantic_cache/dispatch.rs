mod bedrock;
mod family;
pub mod vertex;

use std::slice;
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::embedding_call::Clock;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::text_headers;
use betterlite_models::decisions::{Extra, Json};
use betterlite_models::params::ParameterError;
use betterlite_models::resolution::{CatalogTables, ProviderIdentity, ResolutionRequest, resolve};
use betterlite_models::source::CatalogStore;
use betterlite_openai::compatible_embedding::error::EmbeddingError;
use betterlite_openai::compatible_embedding::{EmbeddingPlan, Mode, request_body, send_embedding};
use betterlite_openai::compatible_wire::{EndpointType, validate_environment};
use betterlite_openai::embedding::{EmbeddingInput, EmbeddingRequest};
use betterlite_openai::openai_base_config::Headers;
use betterlite_provider::azure_dispatch::{call, compose};
use betterlite_provider::embedding_rerank_providers::FamilySettings;
use betterlite_provider::ollama_generate::config::DEFAULT_API_BASE;
use betterlite_provider::ollama_generate::embed::{embed_url, transform_embedding_request};
use betterlite_provider::operation::OperationError;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::Number;
use tokio::sync::OnceCell;

use self::bedrock::Bedrock;
use self::family::cohere_reply;
use self::vertex::VertexRuntime;
use super::reply::{Reply, Vector};
use super::{SemanticDeps, embedder::CallError};

pub struct Providers {
    signing_clock: Arc<dyn Clock>,
    tables: CatalogTables,
    family: Option<FamilySettings>,
    vertex: Option<Arc<VertexRuntime>>,
    bedrock: OnceCell<Bedrock>,
    client: ProxiedClient,
    base: String,
    key: Option<SecretString>,
    org: Option<String>,
    azure: call::Composition,
    global_base: Option<String>,
    ollama_base: String,
    encoding: Option<String>,
    drop_params: bool,
}

#[derive(Deserialize)]
struct Params {
    model: String,
    input: String,
    timeout: f64,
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
    drop_params: Option<bool>,
    allowed_openai_params: Option<Vec<String>>,
}

impl Params {
    fn request(&self, model: Option<String>) -> Result<EmbeddingRequest, serde_json::Error> {
        let encoding_format = serde_json::from_value(serde_json::to_value(&self.encoding_format)?)?;
        Ok(EmbeddingRequest {
            model,
            input: EmbeddingInput::Text(self.input.clone()),
            encoding_format,
            dimensions: self.dimensions,
            user: self.user.clone(),
            passthrough: IndexMap::new(),
        })
    }
}

#[derive(Deserialize)]
struct NestedVectors {
    embeddings: Vec<Vec<f64>>,
}

fn embedding_options(args: &Extra, names: &[&str]) -> Extra {
    args.iter()
        .filter(|(name, value)| names.contains(&name.as_str()) && **value != Json::Null)
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

impl Providers {
    #[must_use]
    pub fn new(deps: &SemanticDeps) -> Self {
        let sdk = &deps.sdk;
        let base = sdk
            .api_base
            .clone()
            .or_else(|| deps.env("OPENAI_BASE_URL"))
            .or_else(|| deps.env("OPENAI_API_BASE"))
            .unwrap_or_else(|| "https://api.openai.com/v1".to_owned());
        let key = sdk
            .api_key
            .clone()
            .or_else(|| sdk.openai_key.clone())
            .or_else(|| deps.env("OPENAI_API_KEY").map(SecretString::from));
        let org = sdk
            .organization
            .clone()
            .or_else(|| sdk.openai_organization.clone());
        let mut azure = call::Composition::from_environment(deps.env.clone());
        azure.globals.api_key.clone_from(&sdk.api_key);
        azure.globals.azure_key.clone_from(&sdk.azure_key);
        azure.globals.api_base.clone_from(&sdk.api_base);
        azure.globals.api_version.clone_from(&sdk.api_version);
        let mut tables = CatalogTables::new(Arc::new(CatalogStore::bundled()));
        tables.environment.clone_from(&deps.env);
        Self {
            signing_clock: Arc::clone(&deps.signing_clock),
            tables,
            family: deps.family.clone(),
            vertex: deps.vertex.as_ref().map(Arc::clone),
            bedrock: OnceCell::new(),
            client: deps.client.clone(),
            base,
            key,
            org,
            azure,
            global_base: sdk.api_base.clone(),
            ollama_base: deps
                .env("OLLAMA_API_BASE")
                .unwrap_or_else(|| DEFAULT_API_BASE.to_owned()),
            encoding: deps.env("LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT"),
            drop_params: deps.drop_params,
        }
    }

    fn resolve(&self, args: &Extra) -> Result<(Params, ProviderIdentity), CallError> {
        let mut options: Params = serde_json::from_value(serde_json::to_value(args)?)?;
        let request = ResolutionRequest {
            model: &options.model,
            custom_llm_provider: options.custom_llm_provider.as_deref(),
            api_base: options.api_base.as_deref(),
            api_key: options.api_key.as_ref(),
        };
        let snapshot = self.tables.model_cost.load();
        let resolved = resolve(&request, &self.tables.context(&snapshot)).map_err(Box::new)?;
        options.model = resolved.model;
        options.api_base = resolved.api_base;
        options.api_key = resolved.api_key.or(options.api_key);
        Ok((options, resolved.provider))
    }

    pub(super) async fn embed(&self, args: Extra) -> Result<Reply, CallError> {
        let (mut options, identity) = self.resolve(&args)?;
        let provider = identity.slug();
        let input = Json::Text(options.input.clone());
        let (url, mut headers, data) = match provider {
            "azure" => self.azure(&options)?,
            "ollama" => {
                let base = self
                    .global_base
                    .as_deref()
                    .or(options.api_base.as_deref())
                    .unwrap_or(&self.ollama_base);
                let data = ollama_body(&options, &args)?;
                (embed_url(base), Headers::new(), data)
            }
            "openai" => self.openai(&options, &input)?,
            "cohere" | "cohere_chat" => self.cohere(&options, &args)?,
            "bedrock" => return self.bedrock(&options, &args).boxed().await,
            "vertex_ai" => return self.vertex_embed(&options, &args).boxed().await,
            _ => return self.family_embed(&options, &identity, &args).boxed().await,
        };
        headers.extend(options.headers.take().unwrap_or_default());
        headers.extend(options.extra_headers.take().unwrap_or_default());
        let plan = EmbeddingPlan {
            url,
            headers,
            data,
            input,
            timeout: Duration::try_from_secs_f64(options.timeout)?,
            mode: Mode::Async,
        };
        let reply = send_embedding(&self.client, &plan)
            .await
            .map_err(Box::new)?;
        normalize_reply(provider, &options, reply)
    }

    fn dimensions(&self, params: &Params) -> Result<Option<u32>, CallError> {
        let explicit = params
            .allowed_openai_params
            .as_ref()
            .is_some_and(|names| names.iter().any(|name| name == "dimensions"));
        if params.dimensions.is_none() || params.model.contains("text-embedding-3") || explicit {
            return Ok(params.dimensions);
        }
        if self.drop_params || params.drop_params == Some(true) {
            return Ok(None);
        }
        Err(CallError::from(Box::new(OperationError::Parameters {
            source: ParameterError::Unsupported {
                model: params.model.clone(),
                names: vec!["dimensions".to_owned()],
            },
        })))
    }

    fn openai(&self, params: &Params, input: &Json) -> Result<(String, Headers, Extra), CallError> {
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
        let mut extra = Extra::new();
        if let Some(size) = self.dimensions(params)? {
            extra.insert("dimensions".to_owned(), Json::Number(Number::from(size)));
        }
        if let Some(user) = &params.user {
            extra.insert("user".to_owned(), Json::Text(user.clone()));
        }
        if let Some(format) = params.encoding_format.as_ref().or(self.encoding.as_ref())
            && !format.trim().eq_ignore_ascii_case("none")
        {
            extra.insert("encoding_format".to_owned(), Json::Text(format.clone()));
        }
        Ok((
            url,
            headers,
            request_body(params.model.clone(), input, extra),
        ))
    }

    fn azure(&self, params: &Params) -> Result<(String, Headers, Extra), CallError> {
        let defaults = call::Credentials::default();
        let credentials = call::Credentials {
            api_base: params.api_base.clone(),
            api_key: params.api_key.clone(),
            api_version: params.api_version.clone(),
            azure_ad_token: params.azure_ad_token.clone(),
            ..defaults
        };
        let embedding = call::EmbeddingCall {
            model: params.model.clone(),
            request: params.request(None)?,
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

fn ollama_body(params: &Params, args: &Extra) -> Result<Extra, CallError> {
    let fields = embedding_options(args, &["dimensions", "truncate", "keep_alive", "options"]);
    let native = serde_json::from_value(serde_json::to_value(fields)?)?;
    let prompts = slice::from_ref(&params.input);
    let body = transform_embedding_request(&params.model, prompts, &native).map_err(Box::new)?;
    Ok(serde_json::from_value(serde_json::to_value(body)?)?)
}

fn normalize_reply(provider: &str, options: &Params, reply: Json) -> Result<Reply, CallError> {
    match provider {
        "cohere" | "cohere_chat" => cohere_reply(reply, &options.model, &options.input),
        "ollama" => {
            let wire: NestedVectors = serde_json::from_value(serde_json::to_value(reply)?)?;
            let data = wire
                .embeddings
                .into_iter()
                .map(|embedding| Vector { embedding })
                .collect();
            Ok(Reply { data })
        }
        _ => Ok(serde_json::from_value(serde_json::to_value(reply)?)?),
    }
}

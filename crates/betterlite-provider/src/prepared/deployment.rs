use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::azure_dispatch::call::Composition;
use crate::bedrock_dispatch::runtime::{BedrockRuntime, identity};
use crate::legacy_dispatch::settings::LegacyInputs;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::{operation::OperationError, prepared::body::convert, provider::Provider};
use betterlite_bedrock::aws_endpoints::live_reads::AwsEnvironment;
use betterlite_config::types::Config;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::controls::{call_params::DropParams, json_value::JsonValue};
use betterlite_models::decisions::Json;
use betterlite_models::headers::affinity::AffinityError;
use betterlite_models::model_registration::builtin::CACHE_PRICING_FIELDS;
use betterlite_models::price_lookup::{PriceLookup as _, PricedModel};
use betterlite_models::token_rates::deployment::DeploymentPricing;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_openai::credentials::{DataResidency, infer_openai_data_residency};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;
use std::time::{Duration, TryFromFloatSecsError};
use thiserror::Error;
use url::Url;
// LiteLLM's DEFAULT_REQUEST_TIMEOUT_SECONDS
const DEFAULT_TIMEOUT_SECONDS: f64 = 6000.0;
const DEFAULT_OPENAI_BASE: &str = "https://api.openai.com/v1";
const RESERVED_PARAMS: [&str; 3] = ["self", "params", "__class__"];
pub struct StreamContext {
    pub runtime: Arc<AnthropicRuntime>,
    pub pricing: Option<StreamPrice>,
    pub residency: Option<DataResidency>,
}
#[derive(Clone)]
pub enum StreamPrice {
    Base(String),
    Custom(Arc<DeploymentPricing>),
}
impl StreamContext {
    pub(crate) fn resolve(&self, configured: &str, served: &str) -> Option<PricedModel> {
        let catalog = &self.runtime.lookup;
        let lookup = |model: &str| catalog.effective_priced_model(model, Some("openai"));
        let rates = match &self.pricing {
            Some(StreamPrice::Base(base)) => return lookup(base),
            Some(StreamPrice::Custom(price)) => price.as_ref(),
            None => return lookup(served).or_else(|| lookup(configured)),
        };
        let mut priced = lookup(configured).unwrap_or_default();
        let tiers = ["_priority", "_flex", "_balanced", "_ultrafast"];
        priced.record.retain(|key, _| {
            (rates.input_token.is_some() && CACHE_PRICING_FIELDS.contains(&key.as_str()))
                || (rates.tiered_pricing.is_some() && key == "output_cost_per_token")
                || tiers.iter().any(|tier| key.ends_with(tier))
        });
        priced.record.append(&mut convert(rates).ok()?);
        priced.tiered_pricing = match &rates.tiered_pricing {
            Some(table) => convert(table).ok()?,
            None => Vec::new(),
        };
        Some(priced)
    }
}
// Keep the same order as the server's deployment IDs, including unpriced rows.
pub struct StreamPrices(Vec<Option<StreamPrice>>);
impl StreamPrices {
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        let sections = &config.sections;
        let info = &sections.model_info_v1.deployments;
        let prices = &sections.deployment_pricing_params.deployments;
        let pins = &sections.vertex_embedding_dispatch.deployments;
        let metadata = &sections.quality_router.deployments;
        let entries = info.iter().zip(prices).zip(metadata);
        let rows = entries.zip(pins).map(|(((model, params), detail), pin)| {
            let mut rates = params.clone();
            rates.input_token = rates.input_token.or(detail.input_cost_per_token);
            if rates != DeploymentPricing::default() {
                Some(StreamPrice::Custom(Arc::new(rates)))
            } else if let Some(Json::Text(name)) = pin.0.get("base_model") {
                Some(StreamPrice::Base(name.clone()))
            } else {
                model.base_model.clone().map(StreamPrice::Base)
            }
        });
        Self(rows.collect())
    }
    #[must_use]
    pub fn select(&self, ids: &[String], id: Option<&str>) -> Option<StreamPrice> {
        if ids.len() != self.0.len() {
            return None;
        }
        self.0.get(identity(ids, id)?)?.clone()
    }
}
// The trusted values a deployment hands to its provider; none of them come from the request body.
#[derive(Debug, Clone)]
pub struct Deployment {
    pub model: String,
    pub api_base: String,
    pub endpoint: Url,
    pub api_key: Option<SecretString>,
    pub authorization: Option<SecretString>,
    pub organization: Option<String>,
    pub timeout: Duration,
    pub max_retries: Option<u32>,
    pub drop_params: Option<DropParams>,
    // the model_list entry's litellm_params.additional_drop_params
    pub additional_drop_params: Vec<String>,
    // litellm.drop_params; a call's own drop_params never turns the 422 resend on
    pub global_drop_params: bool,
    // litellm.openai_system_messages_first, read per call: an openai or azure chat body leads with its system and developer messages
    pub openai_system_messages_first: bool,
    pub provider_affinity_header: Option<String>,
    pub anthropic: Option<Arc<AnthropicRuntime>>,
    pub regional: Option<Arc<RegionalRuntime>>,
    pub self_hosted: Option<Arc<SelfHostedRuntime>>,
    // the server's one subscription runtime, shared by every chatgpt and github_copilot deployment
    pub subscription: Option<Arc<SubscriptionRuntime>>,
    // The model_list entry id, so the regional gateway keeps one uploader per deployment.
    pub model_id: Option<String>,
    // the get_secret answers a Bedrock chat read in its credentials stage (a Nova call keeps an empty one as its mark); None keeps the load-time section values
    pub aws_environment: Option<AwsEnvironment>,
    // the process settings and configured flags main.py's legacy arms read; None keeps B044's deployment-only values
    pub legacy: Option<LegacyInputs>,
}
impl Deployment {
    #[must_use]
    pub fn stream_context(&self) -> Option<StreamContext> {
        let runtime = self.anthropic.as_ref()?;
        let id = self.model_id.as_deref();
        let bedrock = runtime.bedrock.as_ref();
        Some(StreamContext {
            runtime: Arc::clone(runtime),
            pricing: bedrock.and_then(|source| runtime.stream_prices.select(&source.ids, id)),
            residency: infer_openai_data_residency(Some("openai"), Some(&self.api_base)),
        })
    }
    pub(crate) fn bedrock(
        &self,
    ) -> Result<(&AnthropicRuntime, &BedrockRuntime, usize), OperationError> {
        let missing = || OperationError::UnavailableAdapter {
            provider: "bedrock".to_owned(),
        };
        let shared = self.anthropic.as_deref().ok_or_else(missing)?;
        let runtime = shared.bedrock.as_ref().ok_or_else(missing)?;
        let index = identity(&runtime.ids, self.model_id.as_deref()).ok_or_else(missing)?;
        Ok((shared, runtime, index))
    }
    #[must_use]
    pub fn from_chat(deployment: &ChatDeployment) -> Self {
        let model = match &deployment.provider {
            DeploymentProvider::OpenAi { model } => model.clone(),
            DeploymentProvider::Unsupported { model } => stripped_model(model),
        };
        Self {
            model,
            api_base: deployment.api_base.clone(),
            endpoint: deployment.endpoint.clone(),
            api_key: deployment.api_key.clone(),
            authorization: deployment.authorization.clone(),
            organization: deployment.organization.clone(),
            timeout: deployment.timeout,
            max_retries: None,
            drop_params: deployment.drop_policy.drop_params.map(DropParams::Flag),
            additional_drop_params: deployment.drop_policy.additional_drop_params.clone(),
            global_drop_params: deployment.global_drop_params,
            openai_system_messages_first: false,
            provider_affinity_header: None,
            anthropic: None,
            regional: None,
            self_hosted: None,
            subscription: None,
            model_id: Some(deployment.model_id.clone()),
            aws_environment: None,
            legacy: None,
        }
    }
    pub fn from_params(mut params: IndexMap<String, JsonValue>) -> Result<Self, DeploymentError> {
        params.retain(|name, _| !RESERVED_PARAMS.contains(&name.as_str()));
        let mut text = |key| parse::text(params.shift_remove(key), key);
        let model = text("model")?.ok_or(DeploymentError::MissingModel)?;
        let api_base = text("api_base")?.unwrap_or_else(|| String::from(DEFAULT_OPENAI_BASE));
        Ok(Self {
            model,
            endpoint: chat_endpoint(&api_base)?,
            api_base,
            api_key: text("api_key")?.map(SecretString::from),
            authorization: None,
            organization: text("organization")?,
            timeout: parse::seconds(params.shift_remove("timeout"))?,
            max_retries: parse::retries(params.shift_remove("max_retries"))?,
            drop_params: parse::drop_params(params.shift_remove("drop_params")),
            additional_drop_params: Vec::new(),
            global_drop_params: false,
            openai_system_messages_first: false,
            provider_affinity_header: parse::affinity_header(
                params.shift_remove("provider_affinity_header"),
            )?,
            anthropic: None,
            regional: None,
            self_hosted: None,
            subscription: None,
            model_id: None,
            aws_environment: None,
            legacy: None,
        })
    }
    // url userinfo becomes a Basic header that replaces the bearer, exactly like HTTPX's auth flow
    #[must_use]
    pub fn credential(&self) -> Option<SecretString> {
        self.authorization.clone().or_else(|| {
            self.api_key
                .as_ref()
                .map(|key| SecretString::from(format!("Bearer {}", key.expose_secret())))
        })
    }
    #[must_use]
    pub fn endpoint_for(&self, resource: &str) -> Url {
        let mut url = self.endpoint.clone();
        let base = url.path().trim_end_matches("/chat/completions");
        let path = format!("{base}/{resource}");
        url.set_path(&path);
        url
    }
}
// only a prefix that names a provider comes off; an org/model name keeps its slash
fn stripped_model(litellm_model: &str) -> String {
    let composition = Arc::new(Composition::default());
    litellm_model
        .split_once('/')
        .filter(|(slug, _model)| Provider::from_slug(slug, &composition).is_ok())
        .map_or_else(|| litellm_model.to_owned(), |(_, model)| model.to_owned())
}
fn chat_endpoint(api_base: &str) -> Result<Url, DeploymentError> {
    let mut url = Url::parse(api_base).map_err(|source| DeploymentError::ApiBase {
        value: String::from(api_base),
        source,
    })?;
    let path = format!("{}/chat/completions", url.path().trim_end_matches('/'));
    url.set_path(&path);
    Ok(url)
}
#[derive(Debug, Error)]
pub enum DeploymentError {
    #[error("the deployment params name no model")]
    MissingModel,
    #[error("deployment field {field} must be {expected}")]
    FieldType {
        field: &'static str,
        expected: &'static str,
    },
    #[error("deployment max_retries {value:?} is not an integer")]
    MaxRetries { value: String },
    #[error("deployment api_base {value:?} is not a URL: {source}")]
    ApiBase {
        value: String,
        source: url::ParseError,
    },
    #[error("deployment timeout {value} seconds cannot be represented")]
    Timeout {
        value: f64,
        source: TryFromFloatSecsError,
    },
    #[error("deployment provider_affinity_header {value:?} cannot be used: {source}")]
    ProviderAffinityHeader {
        value: String,
        source: AffinityError,
    },
}
impl From<TransportError> for OperationError {
    fn from(source: TransportError) -> Self {
        match source {
            TransportError::ConnectTimeout(_) | TransportError::Deadline(_) => Self::Timeout,
            TransportError::BodyTooLarge { limit } | TransportError::HeadersTooLarge { limit } => {
                Self::TooLarge { limit }
            }
            TransportError::Rejected(_)
            | TransportError::Build(_)
            | TransportError::Connect(_)
            | TransportError::Request(_)
            | TransportError::Body(_)
            | TransportError::InvalidHeader { .. }
            | TransportError::MultipartContentType { .. }
            | TransportError::MultipartBoundaryHeader { .. }
            | TransportError::MultipartBoundary { .. }
            | TransportError::Mock(_)
            | TransportError::Closed
            | TransportError::DrainTimeout { .. }
            | TransportError::TooManyRedirects { .. }
            | TransportError::RedirectTarget { .. }
            | TransportError::RedirectUrl { .. }
            | TransportError::RedirectUserinfo
            | TransportError::RedirectScheme { .. }
            | TransportError::InsecureRedirect
            | TransportError::RedirectBody => Self::Http { source },
        }
    }
}
mod parse;

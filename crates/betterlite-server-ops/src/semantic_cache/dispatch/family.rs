use std::borrow::Cow;
use std::collections::BTreeSet;
use std::slice;
use std::time::Duration;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::{
    Section, embedding_host_settings, embedding_provider_settings, studio_identity,
    voyage_credentials,
};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::ProviderIdentity;
use betterlite_openai::cohere_embedding::request::{
    get_complete_url, map_openai_params, transform_request, validate_environment,
};
use betterlite_openai::cohere_legacy_embedding::decode::populate_embedding_response;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_provider::aiohttp_openai_dispatch::AiohttpOpenAi;
use betterlite_provider::compatible_providers::Compatible;
use betterlite_provider::data_cloud_dispatch::select::embedding_config as cloud_embedding_config;
use betterlite_provider::embedding_rerank_providers::{
    Common, EmbeddingRerank, FamilySettings, embedding,
};
use betterlite_provider::hosted_platform_dispatch::gateway::HostedPlatform;
use betterlite_provider::legacy_dispatch::Legacy;
use betterlite_provider::operation::{
    EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::{Adapter as _, Provider};
use betterlite_provider::regional_host_dispatch::gateway::Regional;
use betterlite_provider::self_hosted_dispatch::SelfHosted;
use betterlite_provider::studio_dispatch::Gemini;
use betterlite_provider::xai_mistral::XaiMistral;
use futures_util::FutureExt as _;
use indexmap::IndexMap;

use super::{CallError, Extra, Json, Params, Providers, Reply, embedding_options};

impl Providers {
    pub(super) async fn cohere_reply(
        &self,
        body: Json,
        model: &str,
        input: &str,
    ) -> Result<Reply, CallError> {
        let encoder = self.tokens.encoding().await?.clone();
        let (model_name, prompt) = (model.to_owned(), input.to_owned());
        self.tokens
            .worker
            .run(move || {
                let response = populate_embedding_response(
                    &serde_json::from_value(serde_json::to_value(body)?)?,
                    &model_name,
                    &[prompt],
                    &encoder,
                )
                .map_err(Box::new)?;
                Ok(serde_json::from_value(serde_json::to_value(response)?)?)
            })
            .await
            .map_err(Box::new)?
    }

    pub(super) fn cohere(
        &self,
        params: &Params,
        args: &Extra,
    ) -> Result<(String, Headers, Extra), CallError> {
        let family = self.family_settings().map_err(Box::new)?;
        let key = family.provider.resolve_api_key(params.api_key.as_ref());
        let standard = serde_json::from_value(serde_json::to_value(embedding_options(
            args,
            &["dimensions", "encoding_format"],
        ))?)?;
        let native = serde_json::from_value(serde_json::to_value(embedding_options(
            args,
            &[
                "input_type",
                "truncate",
                "embedding_types",
                "output_dimension",
                "max_tokens",
            ],
        ))?)?;
        let body = transform_request(
            &params.model,
            slice::from_ref(&params.input),
            &map_openai_params(&standard, native),
        );
        let endpoint = get_complete_url(params.api_base.as_deref());
        Ok((
            endpoint,
            validate_environment(Headers::new(), key.as_ref()),
            serde_json::from_value(serde_json::to_value(body)?)?,
        ))
    }

    pub(super) fn family_settings(&self) -> Result<Cow<'_, FamilySettings>, ConfigError> {
        if let Some(configured) = &self.family {
            return Ok(Cow::Borrowed(configured));
        }
        let env = &self.tables.environment;
        let mut provider = embedding_provider_settings::Raw::default().convert(env)?;
        provider.api_key.clone_from(&self.azure.globals.api_key);
        Ok(Cow::Owned(FamilySettings {
            provider,
            host: embedding_host_settings::Raw::default().convert(env)?,
            voyage: voyage_credentials::Raw::default().convert(env)?,
        }))
    }

    pub(super) async fn family_embed(
        &self,
        params: &Params,
        identity: &ProviderIdentity,
        args: &Extra,
    ) -> Result<Reply, CallError> {
        let name = identity.slug();
        let ProviderIdentity::Known(provider) = identity else {
            return Err(CallError::Unsupported(name.to_owned()));
        };
        if let Some(config) = cloud_embedding_config(*provider) {
            return self.cloud_embedding(params, args, config).boxed().await;
        }
        let (mut deployment, request) = Self::family_inputs(params, args)?;
        let (adapter, prepared) = if let Some(family) = EmbeddingRerank::from_slug(name) {
            (
                Provider::EmbeddingRerank(family),
                self.family_request(params, *provider, &request)?,
            )
        } else {
            self.prepare_adapter(params, name, request, &mut deployment)
                .await?
        };
        let upstream = adapter
            .execute(&self.client, &prepared, &deployment)
            .await
            .map_err(Box::new)?;
        let answer = adapter.decode(&prepared, upstream).map_err(Box::new)?;
        let OperationResult::Embedding(response) = answer else {
            return Err(CallError::Unsupported(name.to_owned()));
        };
        Ok(serde_json::from_value(serde_json::to_value(response)?)?)
    }

    fn family_inputs(
        params: &Params,
        args: &Extra,
    ) -> Result<(Deployment, EmbeddingRequest), CallError> {
        let fields: IndexMap<String, JsonValue> = serde_json::from_value(serde_json::to_value(
            embedding_options(args, &["model", "api_base", "timeout", "drop_params"]),
        )?)?;
        let deployment = Deployment::from_params(fields).map_err(Box::new)?;
        let mut request = params.request(Some(params.model.clone()))?;
        request.passthrough = serde_json::from_value(serde_json::to_value(embedding_options(
            args,
            &[
                "headers",
                "extra_headers",
                "input_type",
                "task_type",
                "title",
                "modality",
                "additional_drop_params",
                "allowed_openai_params",
            ],
        ))?)?;
        Ok((deployment, request))
    }

    async fn prepare_adapter(
        &self,
        params: &Params,
        provider: &str,
        request: EmbeddingRequest,
        deployment: &mut Deployment,
    ) -> Result<(Provider, PreparedRequest), CallError> {
        let adapter =
            resolve_adapter(provider).ok_or_else(|| CallError::Unsupported(provider.to_owned()))?;
        self.adapter_target(params, provider, &adapter, deployment)?;
        let catalog = CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        };
        let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
            model: params.model.clone(),
            request,
        }));
        adapter
            .credentials(&operation, deployment)
            .await
            .map_err(Box::new)?;
        let prepared = adapter
            .prepare(&operation, deployment, &catalog)
            .map_err(Box::new)?;
        Ok((adapter, prepared))
    }

    fn adapter_target(
        &self,
        params: &Params,
        provider: &str,
        adapter: &Provider,
        deployment: &mut Deployment,
    ) -> Result<(), CallError> {
        deployment.model.clone_from(&params.model);
        deployment.api_base = params.api_base.clone().unwrap_or_default();
        deployment.api_key.clone_from(&params.api_key);
        if let Some(runtime) = self.runtimes.get() {
            deployment.self_hosted.clone_from(&runtime.self_hosted);
            deployment.regional.clone_from(&runtime.regional);
        }
        if matches!(adapter, Provider::Gemini(_)) {
            self.studio_target(params, deployment)?;
        }
        if matches!(adapter, Provider::XaiMistral(_)) {
            deployment.model = format!("{provider}/{}", params.model);
        }
        if matches!(provider, "mistral" | "hosted_vllm") && deployment.api_key.is_none() {
            deployment.api_key.clone_from(&self.azure.globals.api_key);
        }
        deployment.global_drop_params = self.drop_params || params.drop_params == Some(true);
        Ok(())
    }

    fn studio_target(&self, params: &Params, deployment: &mut Deployment) -> Result<(), CallError> {
        let env = &self.tables.environment;
        let studio = studio_identity::Raw::default()
            .convert(env)
            .map_err(Box::new)?;
        deployment.api_base = params
            .api_base
            .as_deref()
            .or(self.global_base.as_deref())
            .or_else(|| env.get("GEMINI_API_BASE").map(String::as_str))
            .filter(|base| !base.is_empty())
            .unwrap_or_default()
            .to_owned();
        deployment.api_key = params
            .api_key
            .clone()
            .or(studio.environment_key)
            .or_else(|| self.azure.globals.api_key.clone());
        Ok(())
    }

    fn family_request(
        &self,
        params: &Params,
        provider: ProviderId,
        request: &EmbeddingRequest,
    ) -> Result<PreparedRequest, CallError> {
        let family = self.family_settings().map_err(Box::new)?;
        let extra = params.extra_headers.clone().unwrap_or_default();
        let common = Common {
            provider,
            model: &params.model,
            api_key: params.api_key.as_ref(),
            api_base: params.api_base.as_deref(),
            headers: params.headers.as_ref(),
            extra_headers: &extra,
            settings: &family.provider,
            host: &family.host,
            environment: &self.tables.environment,
            timeout: Duration::try_from_secs_f64(params.timeout)?,
        };
        let prepared = embedding::prepare(&common, request)
            .map_err(|error| Box::new(OperationError::from(error)))?;
        Ok(PreparedRequest::EmbeddingRerank(prepared))
    }
}

fn resolve_adapter(slug: &str) -> Option<Provider> {
    match slug {
        "gemini" => Some(Provider::Gemini(Gemini)),
        "xai" | "mistral" | "codestral" => Some(Provider::XaiMistral(XaiMistral)),
        "aiohttp_openai" => Some(Provider::AiohttpOpenAi(AiohttpOpenAi)),
        "litellm_proxy" => Some(Provider::Legacy(Legacy::LitellmProxy)),
        name => Regional::from_slug(name)
            .map(Provider::Regional)
            .or_else(|| HostedPlatform::from_slug(name).map(Provider::HostedPlatform))
            .or_else(|| Compatible::from_slug(name).map(Provider::Compatible))
            .or_else(|| SelfHosted::from_slug(name).map(Provider::SelfHosted)),
    }
}

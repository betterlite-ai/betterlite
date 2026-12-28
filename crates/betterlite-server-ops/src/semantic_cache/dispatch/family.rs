use std::borrow::Cow;
use std::collections::BTreeSet;
use std::slice;
use std::sync::Arc;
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
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_provider::embedding_rerank_providers::{
    Common, EmbeddingRerank, FamilySettings, embedding,
};
use betterlite_provider::ollama_generate::embed::transform_embedding_request;
use betterlite_provider::operation::{
    EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::{Adapter as _, Provider};
use betterlite_provider::studio_dispatch::Gemini;
use betterlite_provider::xai_mistral::XaiMistral;
use betterlite_tokenizer::engine::tiktoken::{Encoding, TiktokenEngine};
use betterlite_tokenizer::engine::{Engine, assets};
use indexmap::IndexMap;

use super::{CallError, Extra, Json, Params, Providers, Reply, embedding_options};

pub(super) fn cohere_reply(body: Json, model: &str, input: &str) -> Result<Reply, CallError> {
    let vocabulary = assets::bundled(Encoding::Cl100kBase).ok_or(CallError::Vocabulary)?;
    let tokenizer =
        TiktokenEngine::from_bpe_file(Encoding::Cl100kBase, &vocabulary).map_err(Box::new)?;
    let response = populate_embedding_response(
        &serde_json::from_value(serde_json::to_value(body)?)?,
        model,
        &[input.to_owned()],
        &Engine::Tiktoken(Arc::new(tokenizer)),
    )
    .map_err(Box::new)?;
    Ok(serde_json::from_value(serde_json::to_value(response)?)?)
}

impl Providers {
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

    fn family_settings(&self) -> Result<Cow<'_, FamilySettings>, ConfigError> {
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
        let native = matches!(provider, ProviderId::Gemini | ProviderId::Mistral);
        let mut fields: IndexMap<String, JsonValue> =
            serde_json::from_value(serde_json::to_value(embedding_options(
                args,
                &["model", "timeout", "drop_params"],
            ))?)?;
        if native && let Some(base) = &params.api_base {
            fields.insert("api_base".to_owned(), JsonValue::Text(base.clone()));
        }
        let mut deployment = Deployment::from_params(fields).map_err(Box::new)?;
        let (adapter, request) = if native {
            self.native_request(params, args, &mut deployment, *provider)?
        } else {
            let family = EmbeddingRerank::from_slug(name)
                .ok_or_else(|| CallError::Unsupported(name.to_owned()))?;
            (
                Provider::EmbeddingRerank(family),
                self.family_request(params, *provider)?,
            )
        };
        let upstream = adapter
            .execute(&self.client, &request, &deployment)
            .await
            .map_err(Box::new)?;
        let answer = adapter.decode(&request, upstream).map_err(Box::new)?;
        let OperationResult::Embedding(response) = answer else {
            return Err(CallError::Unsupported(name.to_owned()));
        };
        Ok(serde_json::from_value(serde_json::to_value(response)?)?)
    }

    fn native_request(
        &self,
        params: &Params,
        args: &Extra,
        deployment: &mut Deployment,
        provider: ProviderId,
    ) -> Result<(Provider, PreparedRequest), CallError> {
        let mut request = params.request(Some(params.model.clone()))?;
        request.passthrough = serde_json::from_value(serde_json::to_value(embedding_options(
            args,
            &[
                "headers",
                "extra_headers",
                "input_type",
                "task_type",
                "title",
                "additional_drop_params",
            ],
        ))?)?;
        let adapter = if provider == ProviderId::Gemini {
            self.studio_target(params, deployment)?;
            Provider::Gemini(Gemini)
        } else {
            deployment.model = format!("mistral/{}", params.model);
            deployment.api_base = params.api_base.clone().unwrap_or_default();
            let key = params
                .api_key
                .as_ref()
                .or(self.azure.globals.api_key.as_ref());
            deployment.api_key = key.cloned();
            Provider::XaiMistral(XaiMistral)
        };
        deployment.global_drop_params = self.drop_params || params.drop_params == Some(true);
        let catalog = CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        };
        let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
            model: params.model.clone(),
            request,
        }));
        let prepared = adapter
            .prepare(&operation, deployment, &catalog)
            .map_err(Box::new)?;
        Ok((adapter, prepared))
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
    ) -> Result<PreparedRequest, CallError> {
        let family = self.family_settings().map_err(Box::new)?;
        let key = if provider == ProviderId::Voyage {
            params.api_key.as_ref().or(family.voyage.api_key.as_ref())
        } else {
            params.api_key.as_ref()
        };
        let extra = params.extra_headers.clone().unwrap_or_default();
        let common = Common {
            provider,
            model: &params.model,
            api_key: key,
            api_base: params.api_base.as_deref(),
            headers: params.headers.as_ref(),
            extra_headers: &extra,
            settings: &family.provider,
            host: &family.host,
            environment: &self.tables.environment,
            timeout: Duration::try_from_secs_f64(params.timeout)?,
        };
        let request = params.request(Some(params.model.clone()))?;
        let prepared = embedding::prepare(&common, &request)
            .map_err(|error| Box::new(OperationError::from(error)))?;
        Ok(PreparedRequest::EmbeddingRerank(prepared))
    }
}

pub(super) fn ollama_body(params: &Params, args: &Extra) -> Result<Extra, CallError> {
    let names = "dimensions truncate keep_alive options mirostat mirostat_eta mirostat_tau num_ctx num_gqa num_gpu num_thread repeat_last_n repeat_penalty temperature seed stop tfs_z num_predict top_k top_p system template";
    let mut fields = embedding_options(args, &names.split_whitespace().collect::<Vec<_>>());
    if let Some(options) = fields.shift_remove("options") {
        fields.shift_insert(0, "options".to_owned(), options);
    }
    let native = serde_json::from_value(serde_json::to_value(fields)?)?;
    let prompts = slice::from_ref(&params.input);
    let body = transform_embedding_request(&params.model, prompts, &native).map_err(Box::new)?;
    Ok(serde_json::from_value(serde_json::to_value(body)?)?)
}

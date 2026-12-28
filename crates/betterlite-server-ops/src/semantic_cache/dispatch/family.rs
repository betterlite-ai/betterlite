use std::borrow::Cow;
use std::time::Duration;

use betterlite_config::loader::ConfigError;
use betterlite_config::sections::{
    Section, embedding_host_settings, embedding_provider_settings, voyage_credentials,
};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::ProviderIdentity;
use betterlite_provider::embedding_rerank_providers::{
    Common, EmbeddingRerank, FamilySettings, embedding,
};
use betterlite_provider::operation::{OperationError, OperationResult};
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Adapter as _;
use indexmap::IndexMap;

use super::{CallError, Params, Providers, Reply};

impl Providers {
    fn family_settings(&self) -> Result<Cow<'_, FamilySettings>, ConfigError> {
        if let Some(configured) = &self.family {
            return Ok(Cow::Borrowed(configured));
        }
        let env = &self.tables.environment;
        let mut provider = embedding_provider_settings::Raw::default().convert(env)?;
        provider.api_base.clone_from(&self.global_base);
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
    ) -> Result<Reply, CallError> {
        let name = identity.slug();
        let (ProviderIdentity::Known(provider), Some(adapter)) =
            (identity, EmbeddingRerank::from_slug(name))
        else {
            return Err(CallError::Unsupported(name.to_owned()));
        };
        let request = self.family_request(params, *provider)?;
        let timeout = serde_json::from_value(serde_json::to_value(params.timeout)?)?;
        let deployment = Deployment::from_params(IndexMap::from([
            ("model".to_owned(), JsonValue::Text(params.model.clone())),
            ("timeout".to_owned(), timeout),
        ]))
        .map_err(Box::new)?;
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

    fn family_request(
        &self,
        params: &Params,
        provider: ProviderId,
    ) -> Result<PreparedRequest, CallError> {
        let family = self.family_settings().map_err(Box::new)?;
        let mut key = params.api_key.as_ref();
        let mut base = params.api_base.clone();
        if matches!(provider, ProviderId::Cohere | ProviderId::CohereChat) {
            base = family.provider.resolve_api_base(base.as_deref());
        } else if provider == ProviderId::Voyage {
            key = key.or(family.voyage.api_key.as_ref());
        }
        let extra = params.extra_headers.clone().unwrap_or_default();
        let common = Common {
            provider,
            model: &params.model,
            api_key: key,
            api_base: base.as_deref(),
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

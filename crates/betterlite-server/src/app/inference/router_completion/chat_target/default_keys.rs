use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::ModelDeployment;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_provider::provider::Provider;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::completion_request::ports::{ModelMetadata, ProviderLookup};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;

use super::super::identity::r#override;
use super::{ChatTarget, Leg, model_info_id, row_error};
use crate::app::inference::completion_target::targets::Attempt;
use crate::server::chat_setup::entry::{EntrySections, RowError};

mod tests;

struct ManagedEnvironment<'call> {
    secrets: Arc<SecretLookup>,
    environment: &'call BTreeMap<String, String>,
}

impl EnvironmentLookup for ManagedEnvironment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.secret(name)
            .map(|value| value.expose_secret().to_owned())
    }

    fn secret(&self, name: &str) -> Option<SecretString> {
        match self.secrets.get_secret_str(self.environment, name, None) {
            Ok(value) => value.filter(|secret| !secret.expose_secret().is_empty()),
            Err(_error) => {
                tracing::warn!(name, "could not read provider default");
                None
            }
        }
    }
}

impl ChatTarget {
    pub(super) async fn invoke(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
        attempt: Attempt,
    ) -> Result<CallOutcome, CallError> {
        let (ready, arguments) = self.clone().prepare(request).await?;
        if model_info_id(&arguments).is_some() {
            ready.dispatch(arguments, logging, attempt).await
        } else {
            ready.direct(arguments, logging, attempt).await
        }
    }

    async fn prepare(mut self, mut request: RequestMap) -> Result<(Self, RequestMap), CallError> {
        let mut jobs = JoinSet::new();
        jobs.spawn_blocking(move || {
            if let Some(Json::Text(org)) = request.get("organization") {
                Arc::make_mut(&mut self.rows).defaults.organization = Some(org.clone());
            }
            // ChatCalls carries the same live lookup as Shared.secrets, including manager replacements.
            let lookup = ManagedEnvironment {
                secrets: Arc::clone(&self.client.calls.anthropic.secrets.lookup),
                environment: &self.rows.environment,
            };
            let prepared = self.pick_with(&request, Some(&lookup));
            // The async SDK infers the original provider before applying an Azure override.
            if let Ok(picked) = &prepared
                && !azure_override(&request)
                && !picked.api_base.is_empty()
                && let slug @ ("openai" | "azure" | "azure_ai") = Provider::slug(picked)
            {
                self.bridge_arguments(&mut request, picked, slug);
            }
            Arc::make_mut(&mut self.rows).prepared = Some(prepared);
            (self, request)
        });
        let Some(Ok(ready)) = jobs.join_next().await else {
            return Err(CallError::from(plain_error(
                "could not resolve chat deployment",
            )));
        };
        Ok(ready)
    }

    fn bridge_arguments(&self, request: &mut RequestMap, picked: &ChatDeployment, slug: &str) {
        let explicit = text(request, "custom_llm_provider").filter(|name| !name.is_empty());
        // Keep the original arguments on a failed lookup so the SDK reports its own async error.
        if explicit.is_none() && matches!(self.leg, Leg::Async) {
            let metadata: &dyn ModelMetadata = if model_info_id(request).is_some() {
                self
            } else {
                &self.client.metadata
            };
            let lookup = ProviderLookup {
                model: text(request, "model").unwrap_or_default(),
                custom_llm_provider: None,
                api_base: text(request, "api_base")
                    .filter(|base| !base.is_empty())
                    .or_else(|| text(request, "base_url")),
                api_key: None,
            };
            if metadata.resolve_provider(&lookup).is_err() {
                return;
            }
        }
        let azure_ai = explicit.map_or_else(
            || picked.litellm_model.starts_with("azure_ai/"),
            |provider| provider == "azure_ai",
        );
        if explicit != Some(slug) {
            let provider = Json::Text(slug.to_owned());
            request.insert("custom_llm_provider".to_owned(), provider);
        }
        // The SDK classifies a literal azure/ prefix before applying an explicit provider.
        if azure_ai
            && slug == "azure"
            && let DeploymentProvider::Unsupported { model } = &picked.provider
            && let Some(Json::Text(name)) = request.get_mut("model")
        {
            name.clone_from(model);
        }
        if matches!(request.get("api_base"), None | Some(Json::Null)) {
            request.insert("api_base".to_owned(), Json::Text(picked.api_base.clone()));
        }
    }

    // Only the original row distinguishes configured credentials from the environment defaults filled at startup.
    pub(super) fn startup_attempt(
        &self,
        found: &ChatDeployment,
        request: &RequestMap,
        original: Option<&(ModelDeployment, EntrySections)>,
        environment: Option<&dyn EnvironmentLookup>,
    ) -> Result<ChatDeployment, CallError> {
        let mut picked = r#override::for_attempt(found, request)?;
        let (Some(inputs), Some(lookup)) = (original, environment) else {
            return Ok(picked);
        };
        let (mut row, mut sections) = inputs.clone();
        if azure_override(request) {
            sections.custom_llm_provider = Some("azure".to_owned());
        } else if let Some(provider) = text(request, "custom_llm_provider") {
            provider.clone_into(sections.custom_llm_provider.get_or_insert_default());
        }
        if let Some(Json::Bool(given)) = request.get("use_xai_oauth") {
            sections.use_xai_oauth = *given;
        }
        row.litellm_params.model = Some(picked.litellm_model.clone());
        if let Some(Json::Text(_)) = request.get("api_key") {
            row.litellm_params.api_key = picked.api_key.take();
        }
        let fresh = self
            .rows
            .resolve_in(&row, sections, lookup)
            .map_err(|error| row_error(&self.client, &row.model_name, error, true))?;
        picked.provider = fresh.provider;
        picked.use_xai_oauth = fresh.use_xai_oauth;
        picked.api_key = fresh.api_key;
        picked.organization = fresh.organization;
        // The validated base has already lost its query and userinfo. Keep both with their new endpoint.
        picked.api_base = fresh.api_base;
        picked.endpoint = fresh.endpoint;
        picked.authorization = fresh.authorization;
        Ok(picked)
    }

    pub(super) fn resolve_row(
        &self,
        row: &ModelDeployment,
        params: &RequestMap,
        environment: Option<&dyn EnvironmentLookup>,
    ) -> Result<ChatDeployment, RowError> {
        match environment {
            Some(lookup) => EntrySections::of_row(params, &self.rows.environment)
                .and_then(|sections| self.rows.resolve_in(row, sections, lookup)),
            None => self.rows.resolve(row, params),
        }
    }
}

fn azure_override(request: &RequestMap) -> bool {
    matches!(request.get("azure"), Some(Json::Bool(true)))
        || text(request, "deployment_id").is_some()
}

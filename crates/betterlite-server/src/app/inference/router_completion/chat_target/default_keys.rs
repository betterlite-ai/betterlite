use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::types::ModelDeployment;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider as DeploymentProvider};
use betterlite_provider::provider::Provider;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;

use super::super::identity::r#override;
use super::{ChatTarget, CompletionError, EntrySections, Leg, model_info_id, row_error};
use crate::app::inference::completion_target::targets::{Attempt, DeploymentPick as _};

mod tests;

pub(super) type ManagedContext<'call> = ResolutionContext<'call, dyn EnvironmentLookup + 'call>;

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
            let deployment = ready.pick(&arguments)?;
            ready
                .dispatch(arguments, logging, attempt, deployment)
                .await
        } else {
            ready.direct(arguments, logging, attempt).await
        }
    }

    pub(super) async fn prepare(
        mut self,
        mut request: RequestMap,
    ) -> Result<(Self, RequestMap), CallError> {
        let mut jobs = JoinSet::new();
        jobs.spawn_blocking(move || {
            if let Some(Json::Text(org)) = request.get("organization") {
                Arc::make_mut(&mut self.rows).defaults.organization = Some(org.clone());
            }
            // ChatCalls carries the same live lookup as Shared.secrets, including manager replacements.
            let lookup: &dyn EnvironmentLookup = &ManagedEnvironment {
                secrets: Arc::clone(&self.client.calls.anthropic.secrets.lookup),
                environment: &self.rows.environment,
            };
            let snapshot = self.rows.model_cost.load();
            let names = BTreeSet::new();
            let context = self.rows.context(&snapshot, &names, lookup);
            let prepared = self.pick_with(&request, Some(&context));
            // The async SDK infers the original provider before applying an Azure override.
            if let Ok(picked) = &prepared
                && !azure_override(&request)
                && !picked.api_base.is_empty()
                && let slug @ ("openai" | "azure" | "azure_ai") = Provider::slug(picked)
            {
                self.bridge_arguments(&mut request, picked, slug, &context)?;
            }
            Arc::make_mut(&mut self.rows).prepared = Some(prepared);
            Ok((self, request))
        });
        let Some(Ok(ready)) = jobs.join_next().await else {
            let error = plain_error("could not resolve chat deployment");
            return Err(CallError::from(error));
        };
        ready
    }

    fn bridge_arguments(
        &self,
        request: &mut RequestMap,
        picked: &ChatDeployment,
        slug: &str,
        context: &ManagedContext<'_>,
    ) -> Result<(), CallError> {
        let explicit = text(request, "custom_llm_provider").filter(|name| !name.is_empty());
        let azure_ai = explicit.map_or_else(
            || picked.litellm_model.starts_with("azure_ai/"),
            |provider| provider == "azure_ai",
        );
        if explicit.is_none() && matches!(self.leg, Leg::Async) {
            self.resolve_original(request, picked, context, azure_ai)?;
        }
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
        Ok(())
    }

    // The async SDK resolves the caller's original model before the provider is overridden.
    fn resolve_original(
        &self,
        request: &RequestMap,
        picked: &ChatDeployment,
        context: &ManagedContext<'_>,
        azure_ai: bool,
    ) -> Result<(), CallError> {
        let original = ResolutionRequest {
            model: text(request, "model").unwrap_or_default(),
            custom_llm_provider: None,
            api_base: text(request, "api_base")
                .filter(|base| !base.is_empty())
                .or_else(|| text(request, "base_url")),
            api_key: picked.api_key.as_ref(),
        };
        // The same qualified Azure AI model already resolved its managed defaults in this context.
        let same = azure_ai && original.model == picked.litellm_model;
        if !same || original.api_base.is_some() {
            resolve(&original, context).map_err(|error| {
                self.client
                    .deployment_error(original.model, CompletionError::Resolve(error))
            })?;
        }
        Ok(())
    }

    // Only the original row distinguishes configured credentials from the environment defaults filled at startup.
    pub(super) fn startup_attempt(
        &self,
        found: &ChatDeployment,
        request: &RequestMap,
        original: Option<&(ModelDeployment, EntrySections)>,
        context: Option<&ManagedContext<'_>>,
    ) -> Result<ChatDeployment, CallError> {
        let mut picked = r#override::for_attempt(found, request)?;
        let (Some(inputs), Some(resolution)) = (original, context) else {
            return Ok(picked);
        };
        let (mut row, mut sections) = inputs.clone();
        let provider = if azure_override(request) {
            Some("azure")
        } else {
            text(request, "custom_llm_provider")
        };
        if let Some(name) = provider {
            name.clone_into(sections.custom_llm_provider.get_or_insert_default());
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
            .resolve_sections(&row, sections, resolution)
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
}

fn azure_override(request: &RequestMap) -> bool {
    matches!(request.get("azure"), Some(Json::Bool(true)))
        || text(request, "deployment_id").is_some()
}

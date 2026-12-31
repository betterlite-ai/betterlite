use std::collections::BTreeMap;
use std::slice;
use std::sync::Arc;

use betterlite_config::sections::vertex_embedding_dispatch::{PinParams, Settings as VertexPins};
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
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;

use super::super::identity::r#override;
use super::{ChatTarget, model_info_id, row_error, row_of};
use crate::app::inference::completion_target::targets::Attempt;
use crate::server::chat_setup::entry::EntrySections;
use crate::server::chat_setup::vertex_embedding::apply_pins;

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
            // Pin the provider before giving the bridge a fallback URL that could identify another adapter.
            if let Ok(picked) = &prepared
                && !picked.api_base.is_empty()
                && let slug @ ("openai" | "azure" | "azure_ai") = Provider::slug(picked)
            {
                bridge_arguments(&mut request, picked, slug);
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

    // Only the original row distinguishes configured credentials from the environment defaults filled at startup.
    pub(super) fn refresh(
        &self,
        picked: &mut ChatDeployment,
        original: &(ModelDeployment, EntrySections),
        request: &RequestMap,
        environment: &dyn EnvironmentLookup,
    ) -> Result<(), CallError> {
        let (mut row, mut sections) = original.clone();
        if let Some(provider) = text(request, "custom_llm_provider") {
            provider.clone_into(sections.custom_llm_provider.get_or_insert_default());
        }
        row.litellm_params.model = Some(picked.litellm_model.clone());
        if let Some(Json::Text(_)) = request.get("api_key") {
            row.litellm_params.api_key = picked.api_key.take();
        }
        let fresh = self
            .rows
            .resolve_in(&row, sections, environment)
            .map_err(|error| row_error(&self.client, &row.model_name, error, true))?;
        picked.provider = fresh.provider;
        picked.api_key = fresh.api_key;
        picked.organization = fresh.organization;
        // The validated base has already lost its query and userinfo. Keep both with their new endpoint.
        picked.api_base = fresh.api_base;
        picked.endpoint = fresh.endpoint;
        picked.authorization = fresh.authorization;
        Ok(())
    }

    pub(super) fn rebuild(
        &self,
        request: &RequestMap,
        change: Option<(String, RequestMap)>,
        matching: Option<&ChatDeployment>,
        environment: Option<&dyn EnvironmentLookup>,
    ) -> Result<ChatDeployment, CallError> {
        let wanted = model_info_id(request);
        let (model, arguments) = change.unzip();
        let params = arguments.as_ref().unwrap_or(request);
        let mut row = row_of(request, wanted, model);
        // An object without an id leaves generation to ChatDeployment, even when it is empty.
        if !matches!(request.get("model_info"), Some(Json::Object(_))) {
            row.model_info.id = Some(self.direct_key(params, &row.litellm_params)?);
        }
        let result = match environment {
            Some(lookup) => EntrySections::of_row(params, &self.rows.environment)
                .and_then(|sections| self.rows.resolve_in(&row, sections, lookup)),
            None => self.rows.resolve(&row, params),
        };
        let mut rebuilt = result
            .map_err(|error| row_error(&self.client, &row.model_name, error, wanted.is_some()))?;
        if let Some(found) = matching {
            r#override::apply_parameters(&mut rebuilt, found, request)?;
            let mut pins = VertexPins::default();
            pins.deployments.push(PinParams(request.clone()));
            apply_pins(slice::from_mut(&mut rebuilt), &pins);
        }
        Ok(rebuilt)
    }
}

fn bridge_arguments(request: &mut RequestMap, picked: &ChatDeployment, slug: &str) {
    let explicit = text(request, "custom_llm_provider").filter(|name| !name.is_empty());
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

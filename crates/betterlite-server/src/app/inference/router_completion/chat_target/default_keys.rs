use std::collections::{BTreeMap, BTreeSet};
use std::slice;
use std::sync::Arc;

use betterlite_config::sections::vertex_embedding_dispatch::{PinParams, Settings as VertexPins};
use betterlite_config::types::ModelDeployment;
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::ExposeSecret as _;
use tokio::task::JoinSet;

use super::super::identity::{STARTUP_INDEX, r#override, position};
use super::{ChatTarget, model_info_id, row_error, row_of, sdk};
use crate::app::inference::completion_target::targets::Attempt;
use crate::server::chat_setup::entry::{EntrySections, RowError};
use crate::server::chat_setup::vertex_embedding::apply_pins;

mod tests;

struct ManagedEnvironment<'call> {
    secrets: Arc<SecretLookup>,
    environment: &'call BTreeMap<String, String>,
}

impl EnvironmentLookup for ManagedEnvironment<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        match self.secrets.get_secret_str(self.environment, name, None) {
            Ok(value) => value
                .filter(|secret| !secret.expose_secret().is_empty())
                .map(|secret| secret.expose_secret().to_owned()),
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
        let mut target = self.clone();
        let mut jobs = JoinSet::new();
        jobs.spawn_blocking(move || {
            // ChatCalls carries the same live lookup as Shared.secrets, including manager replacements.
            let lookup = ManagedEnvironment {
                secrets: Arc::clone(&target.client.calls.anthropic.secrets.lookup),
                environment: &target.rows.environment,
            };
            let prepared = target.pick_with(&request, Some(&lookup));
            Arc::make_mut(&mut target.rows).prepared = Some(prepared);
            (target, request)
        });
        let Some(Ok((ready, arguments))) = jobs.join_next().await else {
            return Err(CallError::from(plain_error(
                "could not resolve chat deployment",
            )));
        };
        if model_info_id(&arguments).is_some() {
            ready.dispatch(arguments, logging, attempt).await
        } else {
            ready.direct(arguments, logging, attempt).await
        }
    }

    // Only the original row distinguishes configured credentials from the environment defaults filled at startup.
    fn refresh(
        &self,
        picked: &mut ChatDeployment,
        original: &(ModelDeployment, EntrySections),
        request: &RequestMap,
        environment: &dyn EnvironmentLookup,
    ) -> Result<(), CallError> {
        let (mut row, sections) = original.clone();
        row.litellm_params.model = Some(picked.litellm_model.clone());
        if let Some(Json::Text(_)) = request.get("api_key") {
            row.litellm_params.api_key.clone_from(&picked.api_key);
        }
        let fresh = self
            .resolve_managed(&row, sections, environment)
            .map_err(|error| row_error(&self.client, &row.model_name, error, true))?;
        picked.api_key = fresh.api_key;
        picked.organization = fresh.organization;
        // The validated base has already lost its query and userinfo. Keep both with their new endpoint.
        picked.api_base = fresh.api_base;
        picked.endpoint = fresh.endpoint;
        picked.authorization = fresh.authorization;
        Ok(())
    }

    fn resolve_managed(
        &self,
        row: &ModelDeployment,
        sections: EntrySections,
        environment: &dyn EnvironmentLookup,
    ) -> Result<ChatDeployment, RowError> {
        let snapshot = self.rows.model_cost.load();
        let names = BTreeSet::new();
        let context = self.rows.context(&snapshot, &names, environment);
        self.rows.resolve_in(row, sections, &context)
    }

    pub(super) fn pick_with(
        &self,
        request: &RequestMap,
        environment: Option<&dyn EnvironmentLookup>,
    ) -> Result<ChatDeployment, CallError> {
        let wanted = model_info_id(request);
        let startup = &self.client.calls.executor.deployments;
        let index = if request.contains_key(STARTUP_INDEX) {
            position(request)
        } else {
            wanted.and_then(|id| startup.iter().position(|row| row.model_id == id))
        };
        let selected = index.and_then(|slot| startup.get(slot));
        let matching = selected.filter(|row| Some(row.model_id.as_str()) == wanted);
        let original = matching.and_then(|_| self.rows.startup.get(index?));
        let declared = original.and_then(|(_, sections)| sections.custom_llm_provider.as_deref());
        let change = r#override::resolution_override(self, request, matching, declared);
        let mut picked = if let Some(found) = matching.filter(|_| change.is_none()) {
            let mut copy = r#override::for_attempt(found, request)?;
            if let (Some(lookup), Some(inputs)) = (environment, original) {
                self.refresh(&mut copy, inputs, request, lookup)?;
            }
            copy
        } else {
            self.rebuild(request, change, matching, environment)?
        };
        if wanted.is_some() {
            sdk::apply_timeout(request, &mut picked)?;
        }
        Ok(picked)
    }

    fn rebuild(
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
                .and_then(|sections| self.resolve_managed(&row, sections, lookup)),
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

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::other_message_exception;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::model_credentials::{CredentialSource, ROW_SLOT};
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_credentials::resolve::selected_credentials;
use betterlite_router::deployment_credentials::selection::{
    SelectedDeployment, credential_deployment,
};
use betterlite_router::deployment_identity::stable_id::generated_ids;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::api::file_content_route::catalog::{NO_CREDENTIALS, failed};
use crate::api::proxy_endpoint_support::CREDENTIAL_FIELDS;
use crate::state::shared::Shared;

pub(crate) struct ConfigCatalog {
    pub(super) config: Config,
    pub(super) shared: Arc<Shared>,
}

impl ConfigCatalog {
    #[cfg_attr(test, mutants::skip)]
    fn deployment(&self, model_id: &str) -> Option<&ModelDeployment> {
        self.config
            .model_list
            .iter()
            .find(|deployment| deployment.model_info.id.as_deref() == Some(model_id))
            .or_else(|| {
                self.config
                    .model_list
                    .iter()
                    .find(|deployment| deployment.model_name == model_id)
            })
    }
}

#[cfg_attr(test, mutants::skip)]
fn credentials(deployment: &ModelDeployment) -> JsonObject {
    let params = &deployment.litellm_params;
    let model = params
        .model
        .clone()
        .unwrap_or_else(|| deployment.model_name.clone());
    let provider = model.split_once('/').map_or("openai", |(prefix, _)| prefix);
    let mut fields = JsonObject::new();
    if let Some(key) = &params.api_key {
        fields.insert(
            String::from("api_key"),
            Json::Text(key.expose_secret().to_owned()),
        );
    }
    if let Some(base) = &params.api_base {
        fields.insert(String::from("api_base"), Json::Text(base.clone()));
    }
    if let Some(version) = &params.api_version {
        fields.insert(String::from("api_version"), Json::Text(version.clone()));
    }
    fields.insert(
        String::from("custom_llm_provider"),
        Json::Text(provider.to_owned()),
    );
    fields.insert(String::from("model"), Json::Text(model));
    fields
}

#[cfg_attr(test, mutants::skip)]
fn row(deployment: &ModelDeployment) -> DeploymentRow {
    let mut model_info = JsonObject::new();
    if let Some(id) = &deployment.model_info.id {
        model_info.insert(String::from("id"), Json::Text(id.clone()));
    }
    DeploymentRow {
        model_name: deployment.model_name.clone(),
        model_info,
    }
}

impl CredentialSource for ConfigCatalog {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        // get_credentials_for_model answers a missing router before it asks, so only a direct caller sees this
        let Some(router) = self.shared.router.get() else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        let selected = credential_deployment(&snapshot, model_id, team_id);
        let Some(live) = selected.map_err(|error| failed(&error))? else {
            return Ok(None);
        };
        let mut metadata = pinned_metadata(&snapshot, model_id, &live)?;
        let provider = metadata.get("custom_llm_provider");
        if matches!(provider, Some(Json::Text(name)) if name == "vertex_ai") {
            // Only the private pins should supply storage settings, including any named overrides.
            metadata.shift_remove("vertex_project");
            metadata.shift_remove("gcs_bucket_name");
            metadata.shift_remove("bucket_name");
            return Ok(Some(metadata));
        }
        // the startup transport row of exactly the selected deployment: its declared or generated id and its provider
        let ids = generated_ids(&self.config);
        let providers = &self.config.sections.provider_resolution.deployments;
        let mut rows = self.config.model_list.iter().enumerate();
        Ok(rows.find_map(|(index, row)| {
            let mut fields = credentials(row);
            if let Some(Some(name)) = providers.get(index) {
                fields.insert("custom_llm_provider".to_owned(), Json::Text(name.clone()));
            }
            let generated = ids.get(index).and_then(Option::as_deref);
            let id = row.model_info.id.as_deref().or(generated);
            let same = id == live.deployment.id() && fields.get("custom_llm_provider") == provider;
            same.then_some(fields)
        }))
    }

    // LiteLLM leaves llm_router None for an empty model list, and only a router installed later serves the routes
    fn installed(&self) -> bool {
        self.shared.router.get().is_some()
    }
}

// the selected row's fields without credentials; a Vertex row pins its id and catalog position for the live re-read
pub(crate) fn pinned_metadata(
    catalog: &DeploymentCatalog,
    model_id: &str,
    selected: &SelectedDeployment,
) -> Result<JsonObject, ProxyException> {
    let resolved =
        selected_credentials(selected, &NO_CREDENTIALS).map_err(|error| failed(&error))?;
    let mut fields = resolved.fields;
    for field in CREDENTIAL_FIELDS {
        fields.shift_remove(field);
    }
    if matches!(fields.get("custom_llm_provider"), Some(Json::Text(name)) if name=="vertex_ai")
        && let Some(id) = selected.deployment.id()
    {
        fields.insert(SLOT.to_owned(), Json::Text(id.to_owned()));
        let chosen = &selected.deployment;
        // Wildcard substitution changes litellm_params.model but preserves the registered name and model_info.
        let held = catalog.models.iter().position(|row| {
            row.model_name == chosen.model_name && row.model_info == chosen.model_info
        });
        let position = catalog.id_index.get(model_id).copied().or(held);
        let index = position.ok_or_else(|| failed(&"Vertex deployment no longer active"))?;
        fields.insert(ROW_SLOT.to_owned(), Json::Text(index.to_string()));
    }
    Ok(fields)
}

impl CredentialCatalog for ConfigCatalog {
    #[cfg_attr(test, mutants::skip)]
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        Ok(self
            .config
            .model_list
            .iter()
            .map(|deployment| deployment.model_name.clone())
            .collect())
    }

    #[cfg_attr(test, mutants::skip)]
    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        Ok(IndexMap::new())
    }

    #[cfg_attr(test, mutants::skip)]
    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(self.config.model_list.iter().map(row).collect())
    }

    #[cfg_attr(test, mutants::skip)]
    fn resolved_model_info(&self, model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
        Ok(self
            .deployment(model_id)
            .map(row)
            .map(|found| found.model_info))
    }
}

pub(crate) struct ConfigGrants {
    pub(in crate::api::file_read_route) max_recurse_depth: i64,
}

#[async_trait]
impl ModelGrant<ConfigCatalog> for ConfigGrants {
    type Error = ProxyException;

    #[cfg_attr(test, mutants::skip)]
    async fn authorize(
        &self,
        request: &GrantRequest<'_, ConfigCatalog>,
    ) -> Result<(), ProxyException> {
        let Some(token) = request.principal.source_key.0.as_ref() else {
            return Ok(());
        };
        let aliases = BTreeMap::new();
        let context = ModelAccessContext {
            view: None,
            global_model_aliases: &aliases,
            compaction: None,
            provider: &UnresolvedProviderInference,
            max_recurse_depth: self.max_recurse_depth,
        };
        let deps = ResolvedDeps {
            teams: None,
            projects: None,
            admission: None,
            now: 0.0,
        };
        can_key_call_resolved_model(
            &RequestedModels::One(request.model.to_owned()),
            token,
            &context,
            &deps,
        )
        .await
        .map_err(|error| match error {
            EntityModelAccessError::Denied(denial) => denial.as_proxy_exception().clone(),
            other @ (EntityModelAccessError::RecurseDepth { .. }
            | EntityModelAccessError::Member(_)
            | EntityModelAccessError::Project(_)
            | EntityModelAccessError::TeamRow(_)) => other_message_exception(&other.to_string()),
        })
    }
}

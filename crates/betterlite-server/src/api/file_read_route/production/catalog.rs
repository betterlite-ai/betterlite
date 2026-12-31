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
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use secrecy::ExposeSecret as _;
use std::ptr;

use crate::api::file_content_route::catalog::ConfigCatalog as RouterCatalog;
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
        let vertex = |fields: &JsonObject| matches!(fields.get("custom_llm_provider"), Some(Json::Text(name)) if name == "vertex_ai");
        let live = match self.shared.router.get() {
            Some(router) => {
                match (RouterCatalog { router }).credentials_with_provider(model_id, team_id)? {
                    None => return Ok(None),
                    found @ Some(_) => found,
                }
            }
            None => None,
        };
        if live.as_ref().is_some_and(vertex) {
            return Ok(live);
        }
        let rows = &self.config.model_list;
        let providers = &self.config.sections.provider_resolution.deployments;
        // a Vertex row resolves only through the live router, never through its startup position
        Ok(self.deployment(model_id).and_then(|row| {
            let index = rows.iter().position(|item| ptr::addr_eq(item, row))?;
            let mut fields = credentials(row);
            if let Some(Some(name)) = providers.get(index) {
                fields.insert("custom_llm_provider".to_owned(), Json::Text(name.clone()));
            }
            (!vertex(&fields)).then_some(fields)
        }))
    }

    // LiteLLM leaves llm_router None for an empty model list, and a router installed later serves the routes from then on
    fn installed(&self) -> bool {
        !self.config.model_list.is_empty() || self.shared.router.get().is_some()
    }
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
    fn model_access_groups(
        &self,
    ) -> Result<indexmap::IndexMap<String, Vec<String>>, ProxyException> {
        Ok(indexmap::IndexMap::new())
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

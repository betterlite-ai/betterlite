use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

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
use betterlite_core::api::model_credentials::{CredentialSource, MetadataPins, trusted_snapshot};
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_credentials::selection::credential_deployment;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_router::model_catalog_lookup::fields::text;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use subtle::ConstantTimeEq as _;

use crate::api::file_content_route::catalog::{failed, file_credentials, selected_fields};
use crate::state::shared::Shared;

pub(crate) struct ConfigCatalog {
    pub(super) config: Arc<Config>,
    pub(super) metadata: Option<Mutex<Option<MetadataPins>>>,
    pub(super) shared: Arc<Shared>,
}

impl ConfigCatalog {
    fn capture(&self, fields: &mut JsonObject, vertex: bool) {
        // Team lookup can try several providers. Retain only the latest candidate until the route accepts one.
        if let Some(slot) = &self.metadata {
            let held = if vertex {
                file_credentials(fields)
            } else {
                Ok(trusted_snapshot(fields))
            };
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(held);
            fields.shift_remove("api_key");
        }
    }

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
        let Some(router) = self.shared.router.get() else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        let selected = credential_deployment(&snapshot, model_id, team_id);
        let Some(live) = selected.map_err(|error| failed(&error))? else {
            return Ok(None);
        };
        let mut fields = selected_fields(&self.shared, &live).map_err(|error| *error)?;
        let provider = text(&fields, "custom_llm_provider");
        let chosen = &live.deployment;
        if provider == Some("vertex_ai") {
            let unavailable = || failed(&"Vertex deployment no longer active");
            let id = chosen.id().ok_or_else(unavailable)?;
            let active = snapshot
                .models
                .iter()
                .any(|source| source.model_name == chosen.model_name && source.id() == Some(id));
            if !active {
                return Err(unavailable());
            }
            self.capture(&mut fields, true);
            fields.retain(|name, _| matches!(name.as_str(), "model" | "custom_llm_provider"));
            fields.insert(SLOT.to_owned(), Json::Text(id.to_owned()));
        } else {
            let origin = startup_transport(&self.config, chosen, provider);
            let Some((_, values)) = origin else {
                return Ok(None);
            };
            fields = values;
            self.capture(&mut fields, false);
        }
        Ok(Some(fields))
    }

    fn metadata_pins(self) -> Option<MetadataPins> {
        let slot = self.metadata?;
        slot.into_inner().unwrap_or_else(PoisonError::into_inner)
    }

    fn for_metadata(&self) -> Option<Self> {
        Some(Self {
            config: Arc::clone(&self.config),
            metadata: Some(Mutex::new(None)),
            shared: Arc::clone(&self.shared),
        })
    }

    fn installed(&self) -> bool {
        self.shared.router.get().is_some()
    }
}

// Compare declarations before OpenAI defaults are applied. An inherited key and an explicit key are distinct.
fn declared_value(value: Option<&str>, registered: Option<&str>) -> bool {
    match (value, registered) {
        (Some(left), Some(right)) => bool::from(left.as_bytes().ct_eq(right.as_bytes())),
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
    }
}

// Both the config and its startup transports are in configuration order, independent of the live catalog order.
pub(crate) fn startup_transport(
    config: &Config,
    source: &DeploymentSpec,
    provider: Option<&str>,
) -> Option<(usize, JsonObject)> {
    let ids = generated_ids(config);
    let providers = &config.sections.provider_resolution.deployments;
    let mut rows = config.model_list.iter().enumerate();
    rows.find_map(|(index, row)| {
        let generated = ids.get(index).and_then(Option::as_deref);
        let id = row.model_info.id.as_deref().or(generated);
        if id != source.id() || row.model_name != source.model_name {
            return None;
        }
        let mut fields = credentials(row);
        if let Some(Some(name)) = providers.get(index) {
            fields.insert("custom_llm_provider".to_owned(), Json::Text(name.clone()));
        }
        let mut keys = ["api_base", "api_version", "api_key"].into_iter();
        let same = text(&fields, "custom_llm_provider") == provider
            && keys
                .all(|key| declared_value(text(&fields, key), text(&source.litellm_params, key)));
        same.then_some((index, fields))
    })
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

use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::key::can_key_call_model;
use betterlite_auth::key_context::model_access::ModelAccessError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::GrantRequest;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::auth::key_context::errors::model_exception;

// one config deployment, as the router would hand it to get_deployment_credentials_with_provider
struct ConfiguredDeployment {
    model_name: String,
    credentials: JsonObject,
    model_info: JsonObject,
}

// The router's model list, read straight from the loaded config so the file routes can route by model
pub(crate) struct ConfigCatalog {
    deployments: Vec<ConfiguredDeployment>,
}

impl ConfigCatalog {
    pub(crate) fn from_config(config: &Config) -> Self {
        Self {
            deployments: config.model_list.iter().map(configured).collect(),
        }
    }

    fn matching(&self, model_id: &str) -> Option<&ConfiguredDeployment> {
        self.deployments
            .iter()
            .find(|deployment| info_text(&deployment.model_info, "id") == Some(model_id))
            .or_else(|| {
                self.deployments
                    .iter()
                    .find(|deployment| deployment.model_name == model_id)
            })
    }
}

fn info_text<'info>(info: &'info JsonObject, field: &str) -> Option<&'info str> {
    match info.get(field)? {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn configured(deployment: &ModelDeployment) -> ConfiguredDeployment {
    let params = &deployment.litellm_params;
    let model = params.model.clone().unwrap_or_default();
    let mut credentials = JsonObject::new();
    credentials.insert(String::from("model"), Json::Text(model.clone()));
    if let Some((provider, _rest)) = model.split_once('/') {
        credentials.insert(
            String::from("custom_llm_provider"),
            Json::Text(provider.to_owned()),
        );
    }
    if let Some(api_base) = &params.api_base {
        credentials.insert(String::from("api_base"), Json::Text(api_base.clone()));
    }
    if let Some(api_key) = &params.api_key {
        credentials.insert(
            String::from("api_key"),
            Json::Text(api_key.expose_secret().to_owned()),
        );
    }
    if let Some(api_version) = &params.api_version {
        credentials.insert(String::from("api_version"), Json::Text(api_version.clone()));
    }
    let mut model_info = JsonObject::new();
    if let Some(id) = &deployment.model_info.id {
        model_info.insert(String::from("id"), Json::Text(id.clone()));
    }
    ConfiguredDeployment {
        model_name: deployment.model_name.clone(),
        credentials,
        model_info,
    }
}

impl CredentialSource for ConfigCatalog {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        Ok(self
            .matching(model_id)
            .map(|deployment| deployment.credentials.clone()))
    }
}

impl CredentialCatalog for ConfigCatalog {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        Ok(self
            .deployments
            .iter()
            .map(|deployment| deployment.model_name.clone())
            .collect())
    }

    // an empty map is the only answer, so cargo-mutants' default-replacement is equivalent
    #[cfg_attr(test, mutants::skip)]
    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        Ok(IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(self
            .deployments
            .iter()
            .map(|deployment| DeploymentRow {
                model_name: deployment.model_name.clone(),
                model_info: deployment.model_info.clone(),
            })
            .collect())
    }

    fn resolved_model_info(&self, model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
        Ok(self
            .matching(model_id)
            .map(|deployment| deployment.model_info.clone()))
    }
}

// B886's key grant over the caller's own key, the check handle_model_based_routing runs before any credentials
pub(crate) struct ConfigGrants;

#[async_trait]
impl ModelGrant<ConfigCatalog> for ConfigGrants {
    type Error = ProxyException;

    async fn authorize(
        &self,
        request: &GrantRequest<'_, ConfigCatalog>,
    ) -> Result<(), ProxyException> {
        let fallback;
        let key = match request.principal.source_key.0.as_ref() {
            Some(key) => key,
            None => {
                fallback = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))
                    .map_err(|_error| internal("the caller's key could not be read"))?;
                &fallback
            }
        };
        let context = ModelAccessContext {
            view: None,
            global_model_aliases: &BTreeMap::new(),
            compaction: None,
            provider: &UnresolvedProviderInference,
            max_recurse_depth: 0,
        };
        can_key_call_model(
            &RequestedModels::One(request.model.to_owned()),
            key,
            &context,
            None,
        )
        .await
        .map_err(|error| model_exception(&ModelAccessError::Authorize(error)))
    }
}

fn internal(message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: String::from("internal_server_error"),
        param: None,
        code: ExceptionCode::Status(500),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

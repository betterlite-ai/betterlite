use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use axum::response::IntoResponse as _;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{
    AuthorizedCredentialsError, GrantRequest, ModelGrant,
};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use super::response::{self, ModelFailure};
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_model_patterns::{
    ModelAccessRejection, ModelPatternRule, ModelPatternStageInput,
};
use crate::state::ServerState;

pub(super) struct RouteCatalog<'state> {
    pub(super) server: &'state ServerState,
}

impl CredentialSource for RouteCatalog<'_> {
    type Error = Infallible;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Infallible> {
        let Some(deployment) = self
            .server
            .executor
            .deployments
            .iter()
            .find(|deployment| deployment.model_id == model_id)
            .or_else(|| {
                self.server
                    .executor
                    .deployments
                    .iter()
                    .find(|deployment| deployment.model_group == model_id)
            })
        else {
            return Ok(None);
        };
        let mut credentials = JsonObject::new();
        credentials.insert(
            "model".to_owned(),
            Json::Text(deployment.litellm_model.clone()),
        );
        credentials.insert(
            "custom_llm_provider".to_owned(),
            Json::Text(provider_name(&deployment.provider)),
        );
        credentials.insert(
            "api_base".to_owned(),
            Json::Text(deployment.api_base.clone()),
        );
        credentials.insert(
            "api_key".to_owned(),
            deployment
                .api_key
                .as_ref()
                .map_or(Json::Null, |key| Json::Text(key.expose_secret().to_owned())),
        );
        if let Some(organization) = &deployment.organization {
            credentials.insert("organization".to_owned(), Json::Text(organization.clone()));
        }
        Ok(Some(credentials))
    }
}

impl CredentialCatalog for RouteCatalog<'_> {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, Infallible> {
        Ok(self
            .server
            .executor
            .deployments
            .iter()
            .map(|deployment| deployment.model_group.clone())
            .collect())
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, Infallible> {
        Ok(IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, Infallible> {
        Ok(self
            .server
            .executor
            .deployments
            .iter()
            .map(|deployment| {
                let mut model_info = JsonObject::new();
                model_info.insert("id".to_owned(), Json::Text(deployment.model_id.clone()));
                DeploymentRow {
                    model_name: deployment.model_group.clone(),
                    model_info,
                }
            })
            .collect())
    }

    fn resolved_model_info(&self, _model_id: &str) -> Result<Option<JsonObject>, Infallible> {
        Ok(None)
    }
}

pub(super) struct RouteModelGrant {
    pub(super) rule: Arc<ModelPatternRule>,
    pub(super) max_recurse_depth: i64,
}

#[async_trait]
impl<'state> ModelGrant<RouteCatalog<'state>> for RouteModelGrant {
    type Error = ProxyException;

    async fn authorize(
        &self,
        request: &GrantRequest<'_, RouteCatalog<'state>>,
    ) -> Result<(), ProxyException> {
        let stage = ModelPatternStageInput {
            context: AuthContext {
                principal: request.principal.clone(),
            },
            requested: RequestedModels::One(request.model.to_owned()),
            rule: Arc::clone(&self.rule),
            max_recurse_depth: self.max_recurse_depth,
        };
        match crate::auth::auth_model_patterns::run_stage(&stage) {
            Ok(_authorized) => Ok(()),
            Err(ModelAccessRejection::Denied(denial)) => Err(denial.as_proxy_exception().clone()),
            Err(ModelAccessRejection::RecurseDepth { model }) => {
                Err(ProxyException::new(ProxyExceptionInit {
                    message: format!("model fallback depth exceeded for {model}"),
                    error_type: String::from("auth_error"),
                    param: None,
                    code: ExceptionCode::Status(401),
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                }))
            }
        }
    }
}

pub(super) struct NoProviders;

impl ProviderModels for NoProviders {
    fn valid_models(
        &self,
        _provider: Option<&str>,
        _parameters: Option<&ModelParameters>,
    ) -> Option<Vec<String>> {
        None
    }
}

pub(super) fn failure_response(
    error: AuthorizedCredentialsError<ProxyException, Infallible>,
    model: &str,
) -> axum::response::Response {
    match error {
        AuthorizedCredentialsError::Unauthorized(exception) => {
            let status = exception
                .code
                .parse::<u16>()
                .ok()
                .and_then(|code| axum::http::StatusCode::from_u16(code).ok())
                .unwrap_or(axum::http::StatusCode::FORBIDDEN);
            response::ProxyErrorEnvelope {
                status,
                error: exception.to_body(),
            }
            .into_response()
        }
        AuthorizedCredentialsError::Credentials(
            betterlite_core::api::model_credentials::CredentialLookupError::RouterMissing,
        ) => response::no_router_failure(),
        AuthorizedCredentialsError::Credentials(
            betterlite_core::api::model_credentials::CredentialLookupError::ModelNotFound(_),
        ) => response::model_failure(model, ModelFailure::NotFound),
        AuthorizedCredentialsError::Credentials(
            betterlite_core::api::model_credentials::CredentialLookupError::Source {
                source, ..
            },
        ) => match source {},
    }
}

pub(super) fn text_field(credentials: &JsonObject, name: &str) -> Option<String> {
    match credentials.get(name)? {
        Json::Text(value) => Some(value.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

fn provider_name(provider: &betterlite_openai::chat::deployment::Provider) -> String {
    match provider {
        betterlite_openai::chat::deployment::Provider::OpenAi { .. } => String::from("openai"),
        betterlite_openai::chat::deployment::Provider::Unsupported { model } => model
            .split_once('/')
            .map_or_else(|| model.clone(), |(name, _rest)| name.to_owned()),
    }
}

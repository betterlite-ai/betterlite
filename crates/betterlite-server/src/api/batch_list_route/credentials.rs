mod tests;

use super::response;
use crate::api::file_content_route::catalog::{failed, selected_fields as live_fields};
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_model_patterns::{
    ModelAccessRejection, ModelPatternRule, ModelPatternStageInput, run_stage,
};
use crate::state::ServerState;
use async_trait::async_trait;
use axum::response::IntoResponse as _;
use axum::response::Response;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{
    AuthorizedCredentialsError, GrantRequest, ModelGrant,
};
use betterlite_core::api::model_credentials::{CredentialLookupError, CredentialSource};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::python_json::dumps_object;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_credentials::params::CredentialParams;
use betterlite_router::deployment_credentials::resolve::held_deployment;
use betterlite_router::deployment_credentials::selection::{
    SelectedDeployment, credential_deployment,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::iter::once;
use std::sync::Arc;
pub(super) struct RouteCatalog<'state> {
    pub(super) server: &'state ServerState,
}

impl CredentialSource for RouteCatalog<'_> {
    type Error = ProxyException;

    // the installed router selects the deployment; with none, only a startup row of a provider the transport serves answers
    fn credentials_with_provider(
        &self,
        model_id: &str,
        team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        let Some(router) = self.server.shared.router.get() else {
            let row = self.deployment(model_id);
            let served = row.filter(|startup| provider_name(&startup.provider) != "vertex_ai");
            return Ok(served.map(credentials_for_deployment));
        };
        let snapshot = router.catalog_snapshot();
        let found = credential_deployment(&snapshot, model_id, team_id);
        let selected = found.map_err(|error| failed(&error))?;
        selected.map_or(Ok(None), |row| self.selected_fields(&snapshot, &row))
    }
}

impl RouteCatalog<'_> {
    // a Vertex row lists with its own live credentials, any other with the startup transport row it came from
    pub(super) fn selected_fields(
        &self,
        catalog: &DeploymentCatalog,
        selected: &SelectedDeployment,
    ) -> Result<Option<JsonObject>, ProxyException> {
        let fields = live_fields(&self.server.shared, selected).map_err(|error| *error)?;
        let provider = text_field(&fields, "custom_llm_provider");
        if provider.as_deref() == Some("vertex_ai") {
            return Ok(Some(fields));
        }
        let id = selected.deployment.id();
        let params = &selected.deployment.litellm_params;
        // the groups whose live row with this id has its params all inside the selected row's, so a twin id elsewhere never borrows a transport
        let inside = |row: &&DeploymentSpec| {
            let mut own = row.litellm_params.iter();
            row.id() == id && own.all(|(key, value)| params.get(key) == Some(value))
        };
        let rows = catalog.models.iter().filter(inside);
        let origins: Vec<&str> = rows.map(|row| row.model_name.as_str()).collect();
        let mut startup_rows = self.server.executor.deployments.iter();
        let row = startup_rows.find(|startup| {
            id == Some(startup.model_id.as_str())
                && provider == Some(provider_name(&startup.provider))
                && origins.contains(&startup.model_group.as_str())
        });
        Ok(row.map(credentials_for_deployment))
    }

    // Router.alist_batches lists a row with its own litellm_params, so its named credential fills only the keys the row left unset
    pub(super) fn target_fields(
        &self,
        catalog: &DeploymentCatalog,
        row: &DeploymentSpec,
    ) -> Result<Option<JsonObject>, ProxyException> {
        let selected = held_deployment(row).map_err(|error| failed(&error))?;
        let Some(mut fields) = self.selected_fields(catalog, &selected)? else {
            return Ok(None);
        };
        if text_field(&fields, "custom_llm_provider").as_deref() == Some("vertex_ai") {
            let inline =
                CredentialParams::project(&row.litellm_params).map_err(|error| failed(&error))?;
            for (key, value) in inline.fields {
                let own = if let Json::Object(account) = &value {
                    Json::Text(dumps_object(account))
                } else {
                    value
                };
                fields.insert(key, own);
            }
        }
        Ok(Some(fields))
    }

    fn deployment(&self, model_id: &str) -> Option<&ChatDeployment> {
        self.server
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
    }
}
pub(super) fn credentials_for_deployment(deployment: &ChatDeployment) -> JsonObject {
    let mut credentials: JsonObject = [
        ("model", Json::Text(deployment.litellm_model.clone())),
        (
            "custom_llm_provider",
            Json::Text(provider_name(&deployment.provider)),
        ),
        ("api_base", Json::Text(deployment.api_base.clone())),
        (
            "api_key",
            deployment
                .api_key
                .as_ref()
                .map_or(Json::Null, |key| Json::Text(key.expose_secret().to_owned())),
        ),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect();
    if let Some(organization) = &deployment.organization {
        credentials.insert("organization".to_owned(), Json::Text(organization.clone()));
    }
    credentials
}

impl CredentialCatalog for RouteCatalog<'_> {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        Ok(self
            .server
            .executor
            .deployments
            .iter()
            .map(|deployment| deployment.model_group.clone())
            .collect())
    }
    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        Ok(IndexMap::default())
    }
    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(self
            .server
            .executor
            .deployments
            .iter()
            .map(|deployment| DeploymentRow {
                model_name: deployment.model_group.clone(),
                model_info: once(("id".to_owned(), Json::Text(deployment.model_id.clone())))
                    .collect(),
            })
            .collect())
    }
    fn resolved_model_info(&self, _model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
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
        match run_stage(&stage) {
            Ok(_authorized) => Ok(()),
            Err(ModelAccessRejection::Denied(denial)) => Err(denial.as_proxy_exception().clone()),
            Err(ModelAccessRejection::RecurseDepth { model }) => {
                Err(ProxyException::new(ProxyExceptionInit {
                    message: format!("model fallback depth exceeded for {model}"),
                    error_type: String::from("auth_error"),
                    param: None,
                    code: ExceptionCode::Status(401),
                    headers: BTreeMap::default(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::default(),
                }))
            }
        }
    }
}

pub(crate) struct NoProviders;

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
    error: AuthorizedCredentialsError<ProxyException, ProxyException>,
    model: &str,
) -> Response {
    match error {
        AuthorizedCredentialsError::Unauthorized(exception)
        | AuthorizedCredentialsError::Credentials(CredentialLookupError::Source {
            source: exception,
            ..
        }) => {
            let status = response::status_from_code(&exception.code);
            (
                status,
                axum::Json(response::ProxyErrorEnvelope {
                    error: exception.to_body(),
                }),
            )
                .into_response()
        }
        AuthorizedCredentialsError::Credentials(CredentialLookupError::RouterMissing) => {
            response::no_router_failure()
        }
        AuthorizedCredentialsError::Credentials(CredentialLookupError::ModelNotFound(_)) => {
            response::model_failure(model)
        }
    }
}
pub(super) fn text_field(credentials: &JsonObject, name: &str) -> Option<String> {
    match credentials.get(name)? {
        Json::Text(value) => Some(value.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}
pub(super) fn provider_name(provider: &Provider) -> String {
    match provider {
        Provider::OpenAi { .. } => String::from("openai"),
        Provider::Unsupported { model } => model
            .split_once('/')
            .map_or_else(|| model.clone(), |(name, _rest)| name.to_owned()),
    }
}

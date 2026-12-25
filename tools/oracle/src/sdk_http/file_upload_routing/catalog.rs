use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::{Duration, TryFromFloatSecsError};

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::providers::ProviderModels;
use betterlite_core::api::executed_batch_input::provider::HttpGetter;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::file_credentials::routing::{GrantRequest, ModelGrant};
use betterlite_core::api::file_provider_write::UploadInput;
use betterlite_core::api::file_upload_routing::route::RouterFileCreate;
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::records::FileObject;
use indexmap::IndexMap;

use super::DeploymentArg;
use crate::sdk_http::speech_call::API_BASE_SENTINEL;

// Router.get_deployment_credentials_with_provider over the case's model_list
pub(super) struct MockRouter<'call> {
    pub(super) rows: &'call [DeploymentArg],
    pub(super) api_base: &'call str,
}

impl MockRouter<'_> {
    // by deployment id first, then by model_name, as get_credential_deployment looks it up
    fn deployment(&self, model_id: &str) -> Option<&DeploymentArg> {
        for row in self.rows {
            if row.id == model_id {
                return Some(row);
            }
        }
        self.rows.iter().find(|row| row.model_name == model_id)
    }
}

impl CredentialSource for MockRouter<'_> {
    // the case's model_list answers every lookup and cannot fail
    type Error = Infallible;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Infallible> {
        let Some(row) = self.deployment(model_id) else {
            return Ok(None);
        };
        let base = if row.api_base == API_BASE_SENTINEL {
            self.api_base
        } else {
            row.api_base.as_str()
        };
        // custom_llm_provider is the model's prefix, or openai for a bare model
        let provider = row
            .model
            .split_once('/')
            .map_or("openai", |(prefix, _)| prefix);
        let credentials = [
            ("api_key", row.api_key.as_str()),
            ("api_base", base),
            ("model", row.model.as_str()),
            ("custom_llm_provider", provider),
        ];
        Ok(Some(
            credentials
                .into_iter()
                .map(|(name, value)| (name.to_owned(), Json::Text(value.to_owned())))
                .collect(),
        ))
    }
}

impl CredentialCatalog for MockRouter<'_> {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, Infallible> {
        Ok(self.rows.iter().map(|row| row.model_name.clone()).collect())
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, Infallible> {
        Ok(IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, Infallible> {
        let rows = self.rows.iter().map(|row| DeploymentRow {
            model_name: row.model_name.clone(),
            model_info: JsonObject::from([("id".to_owned(), Json::Text(row.id.clone()))]),
        });
        Ok(rows.collect())
    }

    fn resolved_model_info(&self, model_id: &str) -> Result<Option<JsonObject>, Infallible> {
        let row = self.deployment(model_id);
        Ok(row.map(|found| JsonObject::from([("id".to_owned(), Json::Text(found.id.clone()))])))
    }
}

// a key with no model list reaches every model, so authorize_model_for_key passes for each case
pub(super) struct AllowAll;

#[async_trait]
impl<'call> ModelGrant<MockRouter<'call>> for AllowAll {
    type Error = Infallible;

    async fn authorize(
        &self,
        _request: &GrantRequest<'_, MockRouter<'call>>,
    ) -> Result<(), Infallible> {
        Ok(())
    }
}

// the wildcard expansion here has no provider catalogue: no case names a wildcard deployment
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

// B8353 builds Router.acreate_file; until then no case has a router to balance over, so this has no value
pub(super) struct NoBalancer;

#[derive(Debug, thiserror::Error)]
#[error("router balancing is not available in oracle file-upload cases")]
pub(super) struct NoBalancerError;

#[async_trait]
impl RouterFileCreate<(), ()> for NoBalancer {
    type Error = NoBalancerError;

    async fn acreate_file(
        &self,
        _model: &str,
        _request: &UploadInput<(), ()>,
    ) -> Result<FileObject, NoBalancerError> {
        Err(NoBalancerError)
    }
}

// a probe that could not be sent; the probe reads any failure as an upstream with a Files API
#[derive(Debug, thiserror::Error)]
pub(super) enum ProbeError {
    #[error(transparent)]
    Timeout(#[from] TryFromFloatSecsError),
    #[error(transparent)]
    Http(#[from] HttpError),
}

// upstream_lacks_files_api's httpx get, sent through the harness client to the mock
pub(super) struct ClientGetter(pub(super) ProxiedClient);

#[async_trait]
impl HttpGetter for ClientGetter {
    type Error = ProbeError;

    async fn get(
        &self,
        url: &str,
        headers: Option<&BTreeMap<String, String>>,
        timeout_seconds: f64,
    ) -> Result<u16, ProbeError> {
        let timeout = Duration::try_from_secs_f64(timeout_seconds)?;
        let mut request = self.0.client.get(url).timeout(timeout);
        for (name, value) in headers.into_iter().flatten() {
            request = request.header(name, value);
        }
        let built = request.build().map_err(HttpError::Request)?;
        let response = self.0.execute(built).await?;
        Ok(response.status().as_u16())
    }
}

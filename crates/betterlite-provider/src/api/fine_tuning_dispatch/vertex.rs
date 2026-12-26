use std::sync::Arc;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::fine_tuning_create::VertexCreateCall;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::fine_tuning::job::FineTuneJob;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_fine_tuning::execution::TuningTransport;
use betterlite_vertex::vertex_fine_tuning::execution::create::{
    TuningCreateRequest, create_tuning_job,
};
use betterlite_vertex::vertex_fine_tuning::records::request::OriginalHyperparameters;
use jiff::tz::TimeZone;
use secrecy::ExposeSecret as _;

use super::error::FineTuningDispatchError;
use super::requests::deadline;

// The Vertex create's token cache and the catalog its URL resolution reads, built once per session or server.
#[derive(Clone)]
pub struct VertexTuning {
    pub cache: Arc<CredentialCache>,
    pub catalog: Arc<ModelCatalog>,
}

impl VertexTuning {
    // VertexFineTuningAPI.create_fine_tuning_job: the vertex_ai_beta token, the location's tuningJobs URL and the converted job.
    pub(super) async fn create<Transport>(
        &self,
        transport: &Transport,
        call: &VertexCreateCall,
    ) -> Result<FineTuneJob, FineTuningDispatchError>
    where
        Transport: TuningTransport,
    {
        let original = OriginalHyperparameters {
            adapter_size: adapter_size(&call.original_hyperparameters),
        };
        let credentials = call
            .vertex_credentials
            .as_ref()
            .map(|text| ConfiguredCredentials::from_text(text.expose_secret().to_owned()))
            .transpose()
            .map_err(|source| FineTuningDispatchError::VertexCredentials { source })?;
        // Python's datetime.timestamp reads a createTime without an offset in the process's local zone
        let local = LocalTimeContext {
            zone: TimeZone::system(),
        };
        let request = TuningCreateRequest {
            catalog: &self.catalog,
            data: &call.data,
            original_hyperparameters: &original,
            credentials: credentials.as_ref(),
            project: call.vertex_project.as_deref(),
            location: call.vertex_location.as_deref(),
            api_base: (!call.api_base.is_empty()).then_some(call.api_base.as_str()),
            local: &local,
            timeout: Some(deadline(&call.timeout)),
        };
        // the lookup borrows the call's own values, since its future outlives the arguments create_tuning_job lends
        create_tuning_job(transport, &request, |_credentials, _project| {
            self.cache
                .get_access_token(credentials.as_ref(), call.vertex_project.as_deref())
        })
        .await
        // LiteLLM raises a bare Exception with the status in its text, so a Vertex failure is never a provider error
        .map_err(|source| FineTuningDispatchError::VertexTuning {
            source: Box::new(source),
        })
    }
}

// LiteLLM reads adapter_size from the caller's original map, and a falsy value never reaches Vertex
#[must_use]
pub fn adapter_size(original: &Extra) -> Option<String> {
    match original.get("adapter_size")? {
        Json::Text(text) if !text.is_empty() => Some(text.clone()),
        Json::Number(number) if number.as_f64().is_some_and(|value| value != 0.0_f64) => {
            Some(number.to_string())
        }
        Json::Null
        | Json::Bool(_)
        | Json::Number(_)
        | Json::Text(_)
        | Json::List(_)
        | Json::Object(_) => None,
    }
}

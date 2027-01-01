use std::sync::Arc;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::fine_tuning_create::VertexCreateCall;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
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
use tokio::sync::OnceCell;

use super::error::{FineTuningDispatchError, ResponseOrigin};
use super::provider_error::{masked_content, provider_error};
use super::requests::deadline;
use super::transport::{HopClient, follow};

// The Vertex helper reduces a failed POST to status and text. Keep the provider response for this attempt only.
struct Exchange<'call, Transport> {
    transport: &'call Transport,
    failure: OnceCell<FineTuningDispatchError>,
}

impl<Transport> TuningTransport for Exchange<'_, Transport>
where
    Transport: HopClient,
{
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        let (mut response, wire) =
            follow(self.transport, request, self.transport.body_limit(), None).await?;
        if response.status == 200 {
            return Ok(response);
        }
        if (201..300).contains(&response.status) {
            response.body = masked_content(&response.body);
        } else {
            let _first = self
                .failure
                .set(provider_error(&response, ResponseOrigin::Vertex, wire));
        }
        Ok(response)
    }
}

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
        Transport: HopClient,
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
        let exchange = Exchange {
            transport,
            failure: OnceCell::new(),
        };
        let lookup = self
            .cache
            .get_access_token(request.credentials, request.project);
        create_tuning_job(&exchange, &request, |_, _| lookup)
            .await
            .map_err(|source| {
                let failed = exchange.failure.into_inner();
                failed.unwrap_or_else(|| FineTuningDispatchError::VertexTuning {
                    source: Box::new(source),
                })
            })
    }
}

// LiteLLM reads adapter_size from the caller's original map, and a falsy value never reaches Vertex
#[must_use]
pub fn adapter_size(original: &Extra) -> Option<String> {
    match original.get("adapter_size")? {
        Json::Text(text) if !text.is_empty() => Some(text.clone()),
        Json::Number(number) => {
            // Only the coefficient determines zero. A float conversion can lose a nonzero JSON number.
            let text = number.as_str();
            let coefficient = text
                .split_once(['e', 'E'])
                .map_or(text, |(digits, _)| digits);
            coefficient
                .bytes()
                .any(|digit| matches!(digit, b'1'..=b'9'))
                .then(|| text.to_owned())
        }
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

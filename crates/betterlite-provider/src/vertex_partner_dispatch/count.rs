use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_http::proxy::ProxiedClient;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::partner_count::call::{PartnerCountOverrides, PartnerCountRequest};
use betterlite_vertex::partner_count::options::PartnerCountOptions;
use betterlite_vertex::partner_count::response::PartnerCount;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_interactions::mint::{MintAccessToken, MintFuture};
use serde_json::Value;
use std::future::{Future, ready};

use super::EndpointCall;
use super::http::internal_error;

pub(super) async fn execute(
    client: &ProxiedClient,
    call: &EndpointCall,
) -> Result<PartnerCount, VertexAiError> {
    let messages =
        serde_json::from_value(serde_json::to_value(&call.messages).map_err(internal_error)?)
            .map_err(internal_error)?;
    let options: PartnerCountOptions =
        serde_json::from_value(Value::Object(call.optional_params.clone()))
            .map_err(internal_error)?;
    let settings = VertexSettings::default();
    let params = VertexParams {
        project: call.vertex_project.as_deref(),
        ai_project: None,
        location: call.vertex_location.as_deref(),
        ai_location: None,
        credentials: None,
        ai_credentials: None,
    };
    let request = PartnerCountRequest {
        model: &call.model,
        messages: &messages,
        params,
        options: &options,
        settings: &settings,
        api_base: call.api_base.as_deref(),
        overrides: PartnerCountOverrides {
            project: call.vertex_project.as_deref(),
            location: call.vertex_location.as_deref(),
            credentials: None,
        },
    };
    let mint = ResolvedMint(call.access_token.clone());
    betterlite_vertex::partner_count::call::count_tokens(client, &request, &mint).await
}

struct ResolvedMint(AccessToken);

impl MintAccessToken for ResolvedMint {
    fn mint<'mint>(
        &'mint self,
        _credentials: Option<&'mint betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials>,
        _project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        Box::pin(ready(Ok(self.0.clone())))
    }
}

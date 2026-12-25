use super::timeout;
use betterlite_bedrock::batch_call::cancel::{CancelBatchCall, cancel_batch};
use betterlite_bedrock::batch_call::error::BatchCallError;
use betterlite_bedrock::batch_call::transport::{
    ClientConfig, ControlPlaneFactory, ControlPlaneReply, ControlPlaneRequest,
    ControlPlaneTransport,
};
use betterlite_bedrock::bedrock_embedding_io::transport::TransferError;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_core::api::batch_provider_cancel::BedrockCancelCall;
use betterlite_core::api::batch_provider_cancel::connection::CancelParams;
use betterlite_core::api::batch_provider_read::http::DispatchFailure;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_headers};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::batches::records::BatchObject;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::ExposeSecret as _;
use serde_json::value::{RawValue, to_raw_value};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};
use url::Url;

#[derive(Clone)]
pub(in crate::api::batch_routes) struct Control {
    pub(in crate::api::batch_routes) client: ProxiedClient,
    pub(in crate::api::batch_routes) deadline: Duration,
}

pub(super) async fn send(
    client: &ProxiedClient,
    aws: &AwsCredentialChain,
    call: BedrockCancelCall<'_>,
) -> Result<BatchObject, DispatchFailure> {
    let params = call.params;
    let kwargs = credential_args(params)?;
    let factory = Control {
        client: client.clone(),
        deadline: timeout(call.values.timeout).duration()?,
    };
    let input = CancelBatchCall {
        batch_id: call.values.batch_id,
        aws_region_name: params.aws_region_name.as_deref(),
        kwargs: &kwargs,
        now: SystemTime::now(),
    };
    cancel_batch(input, aws, &factory, None)
        .await
        .map_err(|error| {
            if let BatchCallError::Client { status, .. } = &error {
                return DispatchFailure::Status {
                    status: *status,
                    message: error.to_string(),
                };
            }
            DispatchFailure::Connection(error.to_string())
        })
}

impl ControlPlaneFactory for Control {
    type Client = Self;
    fn client(&self, _config: ClientConfig<'_>) -> Self {
        self.clone()
    }
}

impl ControlPlaneTransport for Control {
    async fn send(&self, request: ControlPlaneRequest) -> Result<ControlPlaneReply, TransferError> {
        let missing = |name: &str| {
            TransportError::Rejected(HttpError::Required {
                field_name: name.to_owned(),
            })
        };
        let method =
            Method::from_bytes(request.method.as_bytes()).map_err(|_error| missing("method"))?;
        let url = Url::parse(&request.url).map_err(|_error| missing("url"))?;
        let mut headers = HeaderMap::new();
        for (name, value) in request.headers {
            let field =
                HeaderName::try_from(name.as_str()).map_err(|_error| missing("header name"))?;
            let text = HeaderValue::try_from(value)
                .map_err(|source| TransportError::InvalidHeader { name, source })?;
            headers.append(field, text);
        }
        let call = OutboundRequest {
            method,
            url,
            headers,
            query: Vec::new(),
            body: RequestBody::Empty,
            deadline: self.deadline,
        };
        let reply = self.client.send_buffered(call).await?;
        Ok(ControlPlaneReply {
            status: reply.status,
            headers: text_headers(&reply.headers),
            body: reply.body,
        })
    }
}

pub(in crate::api::batch_routes) fn credential_args(
    params: &CancelParams,
) -> Result<BTreeMap<String, Box<RawValue>>, DispatchFailure> {
    let mut kwargs = BTreeMap::new();
    let credentials = [
        ("aws_access_key_id", params.aws_access_key_id.as_deref()),
        (
            "aws_secret_access_key",
            params
                .aws_secret_access_key
                .as_ref()
                .map(|key| key.expose_secret()),
        ),
        (
            "aws_session_token",
            params
                .aws_session_token
                .as_ref()
                .map(|key| key.expose_secret()),
        ),
    ];
    for (field, value) in credentials {
        if let Some(text) = value {
            let raw = to_raw_value(text)
                .map_err(|error| DispatchFailure::Connection(error.to_string()))?;
            kwargs.insert(field.to_owned(), raw);
        }
    }
    Ok(kwargs)
}

use betterlite_core::api::request_form::values::FormParts;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::passthrough_policies::query_merge::{QueryParameters, QueryValue};
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use http::header::HeaderValue;
use uuid::Uuid;

use super::errors::{BodyFailure, PassThroughError, UpstreamFailure};
use super::types::{IncomingRequest, PreparedRequest};
use betterlite_server_passthrough::passthrough::multipart::make_multipart_http_request;
use betterlite_server_passthrough::passthrough::non_streaming::{
    NonStreamingRequest, non_streaming_request_handler,
};
use betterlite_server_passthrough::passthrough::upstream::UpstreamTarget;

pub struct UpstreamSender {
    pub client: ProxiedClient,
}

impl UpstreamSender {
    pub async fn send(
        &self,
        prepared: &PreparedRequest,
        req: &IncomingRequest,
    ) -> Result<StreamResponse, PassThroughError> {
        let target = UpstreamTarget {
            method: req.method.clone(),
            url: prepared.url.clone(),
            headers: prepared.upstream_headers.clone(),
            query: query_pairs(prepared.requested_query.as_ref()),
            deadline: prepared.timeout,
        };
        if prepared.stream != Some(true) {
            return self.send_buffered(prepared, req, target).await;
        }
        if prepared.is_multipart {
            let Some(form) = req.body.form.as_ref() else {
                return Err(PassThroughError::Body {
                    source: BodyFailure::MissingForm,
                });
            };
            return self.stream_multipart(target, form).await;
        }
        let body = match prepared.signed_raw_body.as_ref() {
            Some(raw) => raw_body(raw),
            None => json_body(&prepared.body)?,
        };
        let request = outbound(target, body);
        self.client.send(request).await.map_err(transport_error)
    }

    async fn stream_multipart(
        &self,
        target: UpstreamTarget,
        form: &FormParts,
    ) -> Result<StreamResponse, PassThroughError> {
        let boundary = Uuid::new_v4().to_string();
        let request = make_multipart_http_request(target, form, &boundary);
        self.client.send(request).await.map_err(transport_error)
    }

    async fn send_buffered(
        &self,
        prepared: &PreparedRequest,
        req: &IncomingRequest,
        target: UpstreamTarget,
    ) -> Result<StreamResponse, PassThroughError> {
        if let Some(raw) = prepared.signed_raw_body.as_ref() {
            let request = outbound(target, raw_body(raw));
            return self.client.send(request).await.map_err(transport_error);
        }
        let parsed =
            serde_json::to_value(&prepared.body).map_err(|source| PassThroughError::Upstream {
                source: UpstreamFailure::Encode { source },
            })?;
        let boundary = Uuid::new_v4().to_string();
        let request = NonStreamingRequest {
            target,
            parsed_body: Some(&parsed),
            form: req.body.form.as_ref(),
            forward_multipart: prepared.is_multipart,
            boundary,
        };
        non_streaming_request_handler(&self.client, request)
            .await
            .map_err(|source| PassThroughError::Upstream {
                source: UpstreamFailure::NonStreaming { source },
            })
    }
}

fn outbound(target: UpstreamTarget, body: RequestBody) -> OutboundRequest {
    OutboundRequest {
        method: target.method,
        url: target.url,
        query: target.query,
        headers: target.headers,
        body,
        deadline: target.deadline,
    }
}

fn raw_body(raw: &Bytes) -> RequestBody {
    RequestBody::Bytes {
        content_type: HeaderValue::from_static("application/octet-stream"),
        data: raw.to_vec(),
    }
}

fn json_body(body: &JsonMap) -> Result<RequestBody, PassThroughError> {
    let data = serde_json::to_vec(body).map_err(|source| PassThroughError::Upstream {
        source: UpstreamFailure::Encode { source },
    })?;
    Ok(RequestBody::Json(data))
}

const fn transport_error(source: TransportError) -> PassThroughError {
    PassThroughError::Upstream {
        source: UpstreamFailure::Transport { source },
    }
}

fn query_pairs(requested: Option<&QueryParameters>) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let Some(params) = requested else {
        return pairs;
    };
    for (name, value) in params {
        match value {
            QueryValue::Single(single) => pairs.push((name.clone(), single.clone())),
            QueryValue::Multiple(values) => {
                pairs.extend(values.iter().map(|entry| (name.clone(), entry.clone())));
            }
        }
    }
    pairs
}

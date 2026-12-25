use super::timeout;
use betterlite_azure::azure_urls::{V1_API_VERSIONS, get_base_azure_url};
use betterlite_core::api::batch_provider_cancel::AzureCancelCall;
use betterlite_core::api::batch_provider_read::http::DispatchFailure;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::url_path::encode_segment;
use betterlite_openai::batches::decode::decode_batch_object;
use betterlite_openai::batches::records::BatchObject;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::ExposeSecret as _;
use std::fmt::Display;
use std::str;
use url::Url;

pub(super) async fn send(
    client: &ProxiedClient,
    call: AzureCancelCall<'_>,
) -> Result<BatchObject, DispatchFailure> {
    let id = encode_segment(call.values.batch_id, "batch_id").map_err(|error| invalid(&error))?;
    let path = format!("/openai/batches/{id}/cancel");
    let target = get_base_azure_url(call.api_base, call.api_version, None, &path)
        .map_err(|error| invalid(&error))?;
    let url = Url::parse(&target).map_err(|error| invalid(&error))?;
    let body = match &call.values.request.extra_body {
        Some(fields) => {
            RequestBody::Json(serde_json::to_vec(fields).map_err(|error| invalid(&error))?)
        }
        None => RequestBody::Empty,
    };
    let request = OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        body,
        headers: headers(&call)?,
        deadline: timeout(call.values.timeout).duration()?,
    };
    let response = client
        .send_buffered(request)
        .await
        .map_err(|error| DispatchFailure::Connection(error.to_string()))?;
    if !(200..300).contains(&response.status) {
        return Err(DispatchFailure::Status {
            status: response.status,
            message: str::from_utf8(&response.body)
                .unwrap_or("Azure cancellation failed")
                .to_owned(),
        });
    }
    decode_batch_object(&response.body)
        .map_err(|error| DispatchFailure::Connection(error.to_string()))
}

fn headers(call: &AzureCancelCall<'_>) -> Result<HeaderMap, DispatchFailure> {
    let mut headers = HeaderMap::new();
    let v1 = call
        .api_version
        .is_some_and(|version| V1_API_VERSIONS.contains(&version));
    let bearer = if v1 {
        call.api_key.or(call.azure_ad_token)
    } else {
        call.azure_ad_token
    };
    let (name, mut value) = if let Some(token) = bearer {
        (
            "authorization",
            HeaderValue::try_from(format!("Bearer {}", token.expose_secret()))
                .map_err(|error| invalid(&error))?,
        )
    } else if let Some(key) = call.api_key {
        (
            "api-key",
            HeaderValue::try_from(key.expose_secret()).map_err(|error| invalid(&error))?,
        )
    } else {
        return Err(DispatchFailure::Connection(String::from(
            "missing Azure credentials",
        )));
    };
    value.set_sensitive(true);
    headers.insert(name, value);
    for (field, text) in call.values.request.extra_headers.iter().flatten() {
        headers.insert(
            HeaderName::try_from(field.as_str()).map_err(|error| invalid(&error))?,
            HeaderValue::try_from(text.as_str()).map_err(|error| invalid(&error))?,
        );
    }
    Ok(headers)
}

fn invalid(error: &dyn Display) -> DispatchFailure {
    DispatchFailure::Status {
        status: 400,
        message: error.to_string(),
    }
}

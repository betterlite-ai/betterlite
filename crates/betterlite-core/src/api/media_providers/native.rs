use std::collections::BTreeMap;
use std::fmt::Display;
use std::time::{Duration, Instant};

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_request};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_openai::videos::reply::VideoObject;
use http::Method;
use thiserror::Error;

use crate::api::image_variations::call::PendingVariation;
use crate::api::image_variations::error::{ImageVariationError, TopazVariationError};
use crate::api::image_variations::topaz::{TopazVariationExecutor, TopazVariationRequest};
use crate::api::runway::video_create::credentials::{VideoCredentials, validate_environment};
use crate::api::runway::video_create::error::RunwayVideoError;
use crate::api::runway::video_lifecycle::{
    LifecycleOperation, cancel::cancel_response, error::VideoLifecycleError, lifecycle_request,
};
use crate::api::topaz::{
    self,
    params::get_complete_url,
    reply::{TopazTiming, transform_response},
    upload::{TopazFile, transform_request},
};
use crate::api::videos_http_transport::multipart::{boundary, with_files};
use crate::api::videos_http_transport::video_config::RequestFile;

#[derive(Debug, Error)]
pub enum CancelError {
    #[error(transparent)]
    Credentials(#[from] RunwayVideoError),
    #[error(transparent)]
    Request(#[from] VideoLifecycleError),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("Runway cancellation returned {status}: {message}")]
    Rejected { status: u16, message: String },
}

pub async fn cancel(
    client: &ProxiedClient,
    id: &str,
    base: Option<&str>,
    credentials: &VideoCredentials,
    version: &str,
) -> Result<VideoObject, CancelError> {
    let job = lifecycle_request(LifecycleOperation::Cancel, id, base)?;
    let pairs: Vec<_> = validate_environment(&BTreeMap::new(), credentials, version)?
        .into_iter()
        .collect();
    let (url, headers) = text_request(&client.client, &Method::DELETE, &job.url, &pairs)?;
    let request = OutboundRequest {
        method: Method::DELETE,
        url,
        headers,
        query: Vec::new(),
        body: RequestBody::Empty,
        deadline: client.limits.read_timeout,
    };
    let raw = client
        .send_following(request)
        .await?
        .buffered(client.limits.body_bytes)
        .await?;
    if raw.status >= 400 {
        return Err(CancelError::Rejected {
            status: raw.status,
            message: decode_replacing_invalid(&raw.body),
        });
    }
    Ok(cancel_response(&raw.body)?)
}

pub struct Topaz<'client> {
    pub client: &'client ProxiedClient,
    pub created: i64,
}

fn failure<E>(error: E) -> TopazVariationError
where
    E: Display,
{
    TopazVariationError {
        status_code: None,
        message: error.to_string(),
    }
}

impl Topaz<'_> {
    fn upload(&self, input: TopazVariationRequest) -> Result<OutboundRequest, ImageVariationError> {
        let base = get_complete_url(Some(&input.api_base));
        let pairs: Vec<_> = topaz::validate_environment(Some(&input.api_key))
            .map_err(failure)?
            .into_iter()
            .collect();
        let (url, headers) =
            text_request(&self.client.client, &Method::POST, &base, &pairs).map_err(failure)?;
        let form = transform_request(TopazFile::from(&input.image), input.optional_params);
        let files: Vec<_> = form
            .files
            .into_iter()
            .map(|(field, file)| RequestFile {
                field,
                filename: Some(file.filename),
                content: file.content.unwrap_or_default(),
                content_type: Some(file.content_type),
            })
            .collect();
        let parts = with_files(&form.data, &files)
            .map_err(|_invalid| failure("invalid Topaz form field"))?;
        let seconds = input.timeout_seconds;
        let deadline = Duration::try_from_secs_f64(seconds)
            .map_err(|_invalid| ImageVariationError::InvalidTimeout { seconds })?;
        Ok(OutboundRequest {
            method: Method::POST,
            url,
            headers,
            query: Vec::new(),
            body: RequestBody::Multipart {
                boundary: boundary(&parts),
                parts,
            },
            deadline,
        })
    }
}

impl TopazVariationExecutor for Topaz<'_> {
    fn execute(
        &self,
        request: TopazVariationRequest,
    ) -> Result<Option<PendingVariation<'_>>, ImageVariationError> {
        let upload = self.upload(request)?;
        Ok(Some(Box::pin(async move {
            let start = Instant::now();
            let raw = self
                .client
                .send_following(upload)
                .await
                .map_err(failure)?
                .buffered(self.client.limits.body_bytes)
                .await
                .map_err(failure)?;
            if raw.status >= 400 {
                return Err(ImageVariationError::Topaz(TopazVariationError {
                    status_code: Some(raw.status),
                    message: decode_replacing_invalid(&raw.body),
                }));
            }
            Ok(transform_response(
                &raw.body,
                TopazTiming::Elapsed(start.elapsed()),
                self.created,
            )
            .response)
        })))
    }
}

use crate::operation::{OperationError, success};
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_openai::videos::reply::VideoObject;
use betterlite_prompts::arguments::json::Object;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::vertex_veo_operation::content::content_response;
use betterlite_vertex::vertex_veo_operation::error::VeoOperationError;
use betterlite_vertex::vertex_veo_operation::request::fetch_operation_request;
use betterlite_vertex::vertex_veo_operation::response::{
    VideoContext, create_response, edit_response, status_response,
};
use betterlite_vertex::vertex_veo_operation::unsupported::UnsupportedOperation;
use betterlite_vertex::vertex_veo_request::create::{CreateInput, create_request};
use betterlite_vertex::vertex_veo_request::edit::{EditInput, edit_request};
use betterlite_vertex::vertex_veo_request::error::VeoRequestError;
use betterlite_vertex::vertex_veo_request::image::B1120Mime;
use http::{HeaderMap, Method};
use std::time::Duration;
use url::Url;

pub mod audio;
pub mod image;
pub mod image_media;
pub mod rerank;
mod tests;

// The operation registry constructs the adapter by name. Borrowed media stay with the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VertexMediaRequest;

pub enum Video<'call> {
    Create {
        model: &'call str,
        input: Box<CreateInput<'call>>,
    },
    Edit(EditInput<'call>),
    Fetch {
        operation: Fetch,
        video_id: &'call str,
        api_base: &'call str,
    },
    Unsupported(UnsupportedOperation),
}

#[derive(Clone, Copy, Debug)]
pub enum Fetch {
    Status,
    Content,
}

#[derive(Clone, Debug)]
pub(crate) enum Decode {
    Created(String),
    Edited,
    Fetched(Fetch),
}

#[derive(Clone, Debug)]
pub struct VertexMediaPrepared {
    pub(crate) url: String,
    pub(crate) body: Object,
    pub(crate) decode: Decode,
}

pub enum VertexMediaResult {
    Video(Box<VideoObject>),
    Content(Vec<u8>),
}

#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error(transparent)]
    Request(#[from] VeoRequestError),
    #[error(transparent)]
    Operation(#[from] VeoOperationError),
}

impl VertexMediaRequest {
    pub fn prepare_video(self, request: Video<'_>) -> Result<VertexMediaPrepared, VideoError> {
        let (url, body, decode) = match request {
            Video::Create { model, input } => {
                let form = create_request(*input, &B1120Mime)?;
                (form.url, form.body, Decode::Created(model.to_owned()))
            }
            Video::Edit(input) => {
                let form = edit_request(&input)?;
                (form.url, form.body, Decode::Edited)
            }
            Video::Fetch {
                operation,
                video_id,
                api_base,
            } => {
                let form = fetch_operation_request(video_id, api_base)?;
                (form.url, form.params, Decode::Fetched(operation))
            }
            Video::Unsupported(operation) => {
                return Err(VideoError::Operation(VeoOperationError::from(operation)));
            }
        };
        Ok(VertexMediaPrepared { url, body, decode })
    }
}

impl VertexMediaPrepared {
    pub fn decode(
        &self,
        body: &[u8],
        settings: &VertexSettings,
        now: i64,
        local: &LocalTimeContext,
    ) -> Result<VertexMediaResult, VeoOperationError> {
        let context = VideoContext {
            provider: Some("vertex_ai"),
            request_data: Some(&self.body),
            settings,
        };
        let video = match &self.decode {
            Decode::Created(model) => create_response(model, body, &context)?,
            Decode::Edited => edit_response(body, &context)?,
            Decode::Fetched(Fetch::Status) => status_response(body, context.provider, now, local)?,
            Decode::Fetched(Fetch::Content) => {
                return content_response(body).map(VertexMediaResult::Content);
            }
        };
        Ok(VertexMediaResult::Video(Box::new(video)))
    }
}

async fn post<Transport>(
    transport: &Transport,
    url: Url,
    mut headers: HeaderMap,
    body: Vec<u8>,
    deadline: Duration,
) -> Result<UpstreamResponse, OperationError>
where
    Transport: TranscriptionTransport,
{
    if let Some(value) = headers.get_mut("authorization") {
        value.set_sensitive(true);
    }
    let request = OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(body),
        deadline,
    };
    let reply = transport
        .send(request)
        .await
        .map_err(|source| OperationError::Http { source })?;
    success(reply)
}

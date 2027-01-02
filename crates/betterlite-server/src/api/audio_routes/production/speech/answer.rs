use std::future::ready;

use betterlite_core::api::speech_call::error::{SpeechCallError, SpeechException, SpeechFailure};
use betterlite_core::api::speech_call_plan::SpeechReturn;
use betterlite_http::error::HttpError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::edenai_common::reported_cost_from_headers;
use betterlite_openai::files::records::BinaryContent;
use futures_util::{StreamExt as _, stream};

use super::client_failure;
use crate::api::audio_routes::calls::{AudioFailure, ServedSpeech, generic_failure};

pub(super) fn served(
    content: BinaryContent,
    deployment: &ChatDeployment,
    eden: bool,
) -> ServedSpeech {
    let content_type = content.headers.get("content-type").cloned();
    let cost = eden
        .then(|| reported_cost_from_headers(&content.headers.into_iter().collect()))
        .flatten();
    ServedSpeech {
        response_cost: cost,
        content_type,
        body: stream::once(ready(Ok::<Vec<u8>, HttpError>(content.body))).boxed(),
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    }
}

pub(super) fn failure(exception: SpeechException) -> AudioFailure {
    let status = match &exception.failure {
        SpeechFailure::Mapped(class) => class.metadata().status_code,
        SpeechFailure::Class { .. } => 500,
    };
    AudioFailure::Other(generic_failure(
        exception.message,
        None,
        None,
        Some(status),
        None,
    ))
}

pub(super) async fn submitted<Pending>(
    result: Result<SpeechReturn<BinaryContent, Pending>, AudioFailure>,
) -> Result<BinaryContent, AudioFailure>
where
    Pending: Future<Output = Result<BinaryContent, SpeechCallError>> + Send,
{
    match result? {
        SpeechReturn::Finished(audio) => Ok(audio),
        SpeechReturn::Coroutine(pending) => pending.await.map_err(client_failure),
    }
}

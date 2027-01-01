use super::super::calls::{
    AudioFailure, ServedTranscription, TranscriptionCallInput, generic_failure,
};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_provider::studio_dispatch::media;

pub(super) async fn transcription(
    executor: &ChatExecutor,
    deployment: &ChatDeployment,
    model: &str,
    call: &TranscriptionCallInput<'_>,
) -> Result<ServedTranscription, AudioFailure> {
    let input = media::StudioTranscriptionInput {
        model,
        audio: call.upload,
        data: call.data,
        api_key: deployment.api_key.as_ref(),
        api_base: (!deployment.api_base.is_empty()).then_some(deployment.api_base.as_str()),
        timeout: deployment.timeout,
    };
    let reply = media::transcribe(&executor.client, &executor.vertex_dispatch_settings, &input)
        .await
        .map_err(studio_failure)?;
    Ok(ServedTranscription {
        response: reply.response,
        additional_headers: reply.additional_headers,
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
        cache_key: None,
    })
}

fn studio_failure(error: media::StudioFailure) -> AudioFailure {
    let mut exception = generic_failure(error.message, None, None, Some(error.status), None);
    // Gemini's mapped exception has an explicit null param, bypassing the missing-field fallback.
    exception.param = None;
    AudioFailure::Other(exception)
}

use crate::openai_dispatch::OpenAiResult;
use crate::openai_dispatch::error::OpenAiProviderError;
use crate::openai_dispatch::logging::{LoggedCall, OpenAiLogger, logged_json};
use crate::openai_dispatch::text::project;
use crate::operation::{ChatCompletion, OperationError, OperationResult};
use crate::prepared::body::convert;
use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::agent_and_diffusion_hosts::{
    inception_fim::InceptionTextCompletionConfig, inception_provider_info,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::text_completion_policy::transform_completion_request;
use betterlite_openai::text_completion_transport::TextCompletionTransport;
use betterlite_openai::text_completion_transport::call::{
    TextCompletionOutcome, TextCompletionRequest,
};
use betterlite_openai::text_completion_transport::error::TextCompletionFailure;
use betterlite_openai::text_completion_transport::sdk::ClientConstructor;
use indexmap::IndexMap;

#[derive(Debug, thiserror::Error)]
pub enum FimError {
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Transport(#[from] TextCompletionFailure),
    #[error(transparent)]
    Projection(#[from] OpenAiProviderError),
}

pub fn resolve(
    request: &mut TextCompletionRequest,
    settings: &Settings,
) -> Result<(), OperationError> {
    let mut selected = request.api_base.clone();
    if selected.as_ref().is_none_or(String::is_empty) {
        selected = request
            .optional_params
            .remove("api_base")
            .map(convert)
            .transpose()?
            .flatten();
    }
    if selected.as_ref().is_none_or(String::is_empty) {
        selected = request
            .optional_params
            .remove("base_url")
            .map(convert)
            .transpose()?
            .flatten();
    }
    let (base, key) =
        inception_provider_info(selected.as_deref(), request.api_key.as_ref(), settings);
    let resolved = base.unwrap_or_default();
    let trimmed = resolved.trim_end_matches('/');
    request.api_base = Some(if trimmed.ends_with("/fim") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/fim")
    });
    request.api_key = key;
    let input = convert(&request.optional_params)?;
    let mut mapped = Object::new();
    InceptionTextCompletionConfig::map_params(&input, &mut mapped);
    request.optional_params.remove("max_completion_tokens");
    request.optional_params.extend(mapped);
    Ok(())
}

pub struct FimCall<'call, Constructor: ClientConstructor> {
    pub request: TextCompletionRequest,
    pub settings: &'call Settings,
    pub text_completion: bool,
    pub supplied: Option<&'call Constructor::Client>,
}

pub async fn dispatch<Constructor, Logger>(
    mut call: FimCall<'_, Constructor>,
    mut transport: TextCompletionTransport<Constructor>,
    logger: &mut Logger,
) -> Result<OperationResult, FimError>
where
    Constructor: ClientConstructor,
    Constructor::Client: Clone,
    Logger: OpenAiLogger + Send,
{
    resolve(&mut call.request, call.settings)?;
    transport.configs.text_completion_inception = transform_completion_request;
    let asynchronous = call.request.acompletion;
    let input = logged_json(&call.request.messages);
    let headers: Option<IndexMap<String, Json>> = call.request.headers.as_ref().map(|headers| {
        headers
            .0
            .iter()
            .map(|(name, value)| (name.clone(), logged_json(value)))
            .collect()
    });
    let begun = transport.begin(
        call.request,
        ProviderId::TextCompletionInception,
        logger.completion(),
    )?;
    if asynchronous {
        logger.post_call(LoggedCall {
            input: input.clone(),
            original_response: Json::Null,
            headers: headers.clone(),
        });
    }
    let sent = transport.send(&begun, call.supplied).await?;
    let outcome = transport.finish(&begun, sent, logger.completion())?;
    let stream_record = (!asynchronous).then_some(LoggedCall {
        input,
        original_response: logged_json(&"stream"),
        headers,
    });
    finish(
        outcome,
        &transport,
        !asynchronous && !call.text_completion,
        logger,
        stream_record,
    )
}

fn finish<Constructor, Logger>(
    outcome: TextCompletionOutcome,
    transport: &TextCompletionTransport<Constructor>,
    project_chat: bool,
    logger: &mut Logger,
    stream_record: Option<LoggedCall>,
) -> Result<OperationResult, FimError>
where
    Logger: OpenAiLogger,
{
    match outcome {
        TextCompletionOutcome::Stream(stream) => {
            if let Some(record) = stream_record {
                logger.post_call(record);
            }
            Ok(OperationResult::OpenAi(OpenAiResult::TextStream(Box::new(
                stream,
            ))))
        }
        TextCompletionOutcome::Buffered(reply) => {
            let response = convert(reply.response)?;
            if project_chat {
                let chat = project(&response, &(transport.now)(), transport.next_id)?;
                return Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
                    chat,
                ))));
            }
            Ok(OperationResult::OpenAi(OpenAiResult::Text(Box::new(
                response,
            ))))
        }
    }
}

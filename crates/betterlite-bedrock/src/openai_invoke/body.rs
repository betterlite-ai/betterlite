use betterlite_context::bedrock_model::split_bedrock_region_path;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_content::{ChatContent, ChatContentError, Mode};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::media::error::MediaError;
use betterlite_prompts::media::inline::{
    RemoteMediaFetcher, async_inline_remote_media, inline_remote_media,
};
use betterlite_prompts::media::parts::INLINE_REMOTE_IMAGE_URLS;
use betterlite_prompts::message_content::Message;
use thiserror::Error;

use super::Surface;
use super::urls::model_id;
use crate::aws_settings::AUTHENTICATION_PARAMS;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransformMode {
    Sync,
    Async,
}

#[derive(Debug, Error)]
pub enum BodyError {
    #[error(transparent)]
    Content(#[from] ChatContentError),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error("messages could not be converted")]
    Shape(#[from] serde_json::Error),
}

pub async fn transform_request<F>(
    surface: Surface,
    parent: ChatContent<'_>,
    mode: TransformMode,
    fetcher: &F,
) -> Result<Object, BodyError>
where
    F: RemoteMediaFetcher + Sync,
{
    let (model, messages) = match surface {
        Surface::Invoke => (model_id(parent.model).to_owned(), parent.messages.to_vec()),
        Surface::Runtime => {
            let (_, stripped) = split_bedrock_region_path(parent.model);
            let inlined = inline_messages(parent.messages, mode, fetcher).await?;
            (stripped, inlined)
        }
    };
    let options = parent
        .optional_params
        .iter()
        .filter(|(name, _)| {
            !AUTHENTICATION_PARAMS.contains(&name.as_str())
                && (surface == Surface::Runtime || name.as_str() != "stream")
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let transform = ChatContent {
        model: &model,
        messages: &messages,
        optional_params: &options,
        ..parent
    };
    let parent_mode = match mode {
        TransformMode::Sync => Mode::Sync,
        TransformMode::Async => Mode::AsyncSubclass,
    };
    Ok(transform.transform(parent_mode)?.to_body()?)
}

async fn inline_messages<F>(
    messages: &[ChatMessage],
    mode: TransformMode,
    fetcher: &F,
) -> Result<Vec<ChatMessage>, BodyError>
where
    F: RemoteMediaFetcher + Sync,
{
    let typed: Vec<Message> = serde_json::from_slice(&serde_json::to_vec(messages)?)?;
    let inlined = match mode {
        TransformMode::Sync => {
            inline_remote_media(&typed, &INLINE_REMOTE_IMAGE_URLS, fetcher).await?
        }
        TransformMode::Async => {
            async_inline_remote_media(&typed, &INLINE_REMOTE_IMAGE_URLS, fetcher).await?
        }
    };
    Ok(serde_json::from_slice(&serde_json::to_vec(&inlined)?)?)
}

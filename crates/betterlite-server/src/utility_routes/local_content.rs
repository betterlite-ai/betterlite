use std::sync::Arc;

use betterlite_config::tls::Verification;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::media_fetch::fetcher::Fetcher;
use betterlite_tokenizer::count::request::{Message, MessageContent};
use betterlite_tokenizer::count::text::Texter;
use betterlite_tokenizer::media::count::count_token_media;
use betterlite_tokenizer::media::settings::Settings as MediaSettings;
use betterlite_tokenizer::media::wire::TokenMedia;
use indexmap::IndexMap;
use serde_json::value::RawValue;

use super::TokenCountRequest;
use super::decode;
use super::local_count::LocalCountError;

// the messages B196 counts, with every content list moved to the media count and the system string or list prepended
pub(super) fn prepared_messages(
    request: &TokenCountRequest,
) -> Result<(Option<Vec<Message>>, Vec<Vec<Box<RawValue>>>), LocalCountError> {
    let mut media = Vec::new();
    let Some(raw_messages) = &request.messages else {
        return Ok((None, media));
    };
    let mut decoded: Vec<Message> = decode(raw_messages)?;
    for (message, raw) in decoded.iter_mut().zip(raw_messages) {
        let Some(items) = content_items(raw)? else {
            continue;
        };
        media.push(items);
        message.content = Some(MessageContent::Text(String::new()));
    }
    if let Some(system) = &request.system
        && let Some(raw) = system_object(system)
    {
        let mut message: Message = decode(&raw)?;
        if let Some(items) = content_items(&raw)? {
            media.push(items);
            message.content = Some(MessageContent::Text(String::new()));
        }
        decoded.insert(0, message);
    }
    Ok((Some(decoded), media))
}

// LiteLLM's `_system_message`: only a non-empty string or list becomes a system message
fn system_object(system: &Json) -> Option<JsonObject> {
    match system {
        Json::Text(text) if text.is_empty() => None,
        Json::List(items) if items.is_empty() => None,
        Json::Text(_) | Json::List(_) => Some(IndexMap::from([
            (String::from("role"), Json::Text(String::from("system"))),
            (String::from("content"), system.clone()),
        ])),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) => None,
    }
}

fn content_items(raw: &JsonObject) -> Result<Option<Vec<Box<RawValue>>>, LocalCountError> {
    match raw.get("content") {
        Some(Json::List(items)) => Ok(Some(raw_items(items)?)),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Ok(None),
    }
}

// tools are counted only alongside messages, as LiteLLM drops them for a text-only count
pub(super) fn used_tools(request: &TokenCountRequest, with_messages: bool) -> Option<Vec<Json>> {
    if !with_messages {
        return None;
    }
    let entries = request.tools.as_ref()?;
    Some(entries.iter().cloned().map(Json::Object).collect())
}

fn raw_items(items: &[Json]) -> Result<Vec<Box<RawValue>>, serde_json::Error> {
    let mut raws = Vec::with_capacity(items.len());
    for item in items {
        raws.push(RawValue::from_string(serde_json::to_string(item)?)?);
    }
    Ok(raws)
}

// the content lists B196 cannot count as text: images and text blocks, through B196's media counter
pub(super) async fn media_total(
    texter: &Texter<'_>,
    config: &Config,
    client: &Arc<ProxiedClient>,
    media: Vec<Vec<Box<RawValue>>>,
    mut total: usize,
) -> Result<usize, LocalCountError> {
    if media.iter().all(Vec::is_empty) {
        return Ok(total);
    }
    let fetcher = image_fetcher(config, client)?;
    let media_settings = MediaSettings::default();
    for items in media {
        if items.is_empty() {
            continue;
        }
        let counted = count_token_media(
            texter,
            &TokenMedia { content: items },
            &media_settings,
            &fetcher,
        )
        .await?;
        let tokens =
            usize::try_from(counted.tokens).map_err(|_conversion| LocalCountError::Overflow)?;
        total = total.checked_add(tokens).ok_or(LocalCountError::Overflow)?;
    }
    Ok(total)
}

// B5083's fetcher: the resolved client, the user-URL policy and the image download size limit
fn image_fetcher(
    config: &Config,
    client: &Arc<ProxiedClient>,
) -> Result<Fetcher<SystemResolver>, LocalCountError> {
    let policy = &config.sections.user_url_policy;
    let validator = UrlValidator::new(
        SystemResolver,
        &policy.user_url_allowed_hosts,
        &Verification::Enabled,
    );
    Fetcher::new(
        client.as_ref().clone(),
        UserUrlFetcher {
            validator,
            validation: policy.user_url_validation,
        },
        config.sections.image_url_download.max_download_size_mb,
        Arc::new(|| 0.0_f64),
    )
    .map_err(|source| LocalCountError::Fetch { source })
}

use super::{Deployment, OperationError, failed};
use betterlite_config::sections::{
    Section as _, codestral_credentials, mistral_credentials, xai_identity,
};
use betterlite_openai::xai_chat;
use std::collections::BTreeMap;
use url::Url;

pub(super) fn resolve(target: &Deployment, slug: &str) -> Result<Deployment, OperationError> {
    let mut resolved = target.clone();
    let runtime = target.self_hosted.as_deref();
    let empty = BTreeMap::new();
    let environment = runtime.map_or(&empty, |state| &state.environment);
    let (base, key) = match slug {
        "xai" => {
            let settings = xai_identity::Raw::default()
                .convert(environment)
                .map_err(failed)?;
            let info = xai_chat::provider_info(None, None, &settings);
            (info.api_base, info.api_key)
        }
        "codestral" => {
            let settings = codestral_credentials::Raw::default()
                .convert(environment)
                .map_err(failed)?;
            (settings.chat_base, settings.chat_key)
        }
        _ => {
            let settings = mistral_credentials::Raw::default()
                .convert(environment)
                .map_err(failed)?;
            let (base, key) = settings.resolve(
                runtime.and_then(|state| state.settings.api_base.as_deref()),
                runtime.and_then(|state| state.settings.api_key.as_ref()),
            );
            (base.to_owned(), key.cloned())
        }
    };
    if target.api_base.is_empty() {
        let url = format!("{}/chat/completions", base.trim_end_matches('/'));
        resolved.endpoint = Url::parse(&url).map_err(failed)?;
        resolved.api_base = base;
    }
    resolved.api_key = resolved.api_key.or(key);
    Ok(resolved)
}

use super::{
    PreparedChat, PreparedHttp, PreparedRequest, TransformRetry, XaiMistralPrepared,
    authorization_value,
};
use betterlite_openai::{
    xai_batches::transformation::get_xai_api_base, xai_identity::models_request,
};
use http::{HeaderMap, Method, header::AUTHORIZATION};
use secrecy::ExposeSecret as _;

pub(super) fn models(target: &Deployment) -> Result<PreparedRequest, OperationError> {
    let settings = xai_identity::Raw::default()
        .convert(&BTreeMap::new())
        .map_err(failed)?;
    let base = get_xai_api_base(Some(&target.api_base), &settings);
    let key = target.credential().ok_or(OperationError::MissingApiKey)?;
    let plan = models_request(Some(&key), Some(&base), &settings).map_err(failed)?;
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, authorization_value(key.expose_secret())?);
    let http = PreparedHttp {
        method: Method::GET,
        url: Url::parse(&plan.url).map_err(failed)?,
        headers,
        body: Vec::new(),
        deadline: target.timeout,
        body_limit: None,
    };
    let chat = PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: None,
    };
    Ok(PreparedRequest::XaiMistral(XaiMistralPrepared {
        chat: Box::new(chat),
        stream: false,
        xai: true,
        search: None,
        failure: None,
    }))
}

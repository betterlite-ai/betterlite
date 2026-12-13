use super::{
    ChatOperation, Deployment, OperationError, PreparedChat, PreparedHttp, PreparedRequest,
    TransformRetry, XaiMistralAuth, XaiMistralPrepared, body, failed, failure, search, target,
};
use betterlite_openai::chat_choices::endpoint::complete_url;
use betterlite_prompts::arguments::json::Json;
use http::Method;
use std::sync::Arc;
use url::Url;

pub(super) fn prepare_chat(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    slug: &str,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let xai = slug == "xai";
    let search = (xai
        && chat
            .request
            .passthrough
            .get("web_search_options")
            .is_some_and(|options| !options.is_null()))
    .then(|| model.replace("responses/", ""));
    let oauth = xai
        && chat
            .request
            .passthrough
            .get("use_xai_oauth")
            .is_some_and(|value| value.as_bool() == Some(true));
    let failure = if xai && search.is_none() {
        Some(Arc::new(failure::Failure::new(chat, model)?))
    } else {
        None
    };
    let built = prepare_http(chat, deployment, model, search.as_deref(), stream);
    let http = built.inspect_err(|error| {
        if let Some(log) = &failure {
            log.post(error);
        }
    })?;
    let prepared = PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: chat.request.model.clone(),
    };
    Ok(PreparedRequest::XaiMistral(XaiMistralPrepared {
        chat: Box::new(prepared),
        xai,
        stream,
        auth: XaiMistralAuth::from(oauth),
        search,
        failure,
    }))
}

fn payload(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    search_model: Option<&str>,
    stream: bool,
) -> Result<(Url, Vec<u8>), OperationError> {
    if let Some(name) = search_model {
        // LiteLLM validates the optional chat parameters before it invokes the Responses bridge.
        let _validated = body::chat_body(chat, deployment, model)?;
        let body = search::kwargs(chat, name, stream, deployment)?;
        return Ok((deployment.endpoint_for("responses"), body));
    }
    let mut data = body::chat_body(chat, deployment, model)?;
    if stream {
        data.insert("stream".to_owned(), Json::Bool(true));
    }
    let body = serde_json::to_vec(&data).map_err(|source| OperationError::Encode { source })?;
    let url = Url::parse(&complete_url(Some(&deployment.api_base)))
        .map_err(|error| failed(error.to_string()))?;
    Ok((url, body))
}

fn prepare_http(
    chat: &ChatOperation,
    deployment: &Deployment,
    model: &str,
    search: Option<&str>,
    stream: bool,
) -> Result<PreparedHttp, OperationError> {
    let headers = target::headers(deployment, chat)?;
    let (url, body) = payload(chat, deployment, model, search, stream)?;
    Ok(PreparedHttp {
        method: Method::POST,
        url,
        headers,
        body,
        deadline: deployment.timeout,
        body_limit: None,
    })
}

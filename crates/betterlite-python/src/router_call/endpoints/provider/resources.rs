use std::time::Duration;

use super::{Target, convert, failed, openai_defaults};
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::openai_credentials::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_http::proxy::{JsonPost, ProxiedClient};
use betterlite_models::decisions::Json;
use betterlite_openai::batches::http::HttpConstructor;
use betterlite_openai::batches::sdk::{ClientSettings, Connection, Timeout};
use betterlite_openai::batches::{BatchOperation, BatchesApi};
use betterlite_openai::vector_stores::reply::{ReplyKind, decode_vector_reply};
use betterlite_openai::vector_stores::store::search_request;
use betterlite_openai::vector_stores::{complete_url, get_auth_credentials};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use url::Url;

pub(super) async fn retrieve(
    client: &ProxiedClient,
    target: Target,
    args: &RequestMap,
) -> Result<Json, GenericError> {
    let defaults = openai_defaults(&process_environment());
    let api = BatchesApi {
        constructor: HttpConstructor {
            transport: client.clone(),
            environment_key: defaults.api_keys.first().cloned(),
            environment_organization: defaults.organization,
            environment_project: None,
        },
    };
    let settings = ClientSettings {
        api_key: target.api_key,
        api_base: target
            .api_base
            .or_else(|| defaults.api_bases.first().cloned()),
        timeout: target.timeout.map(Timeout::Seconds),
        organization: target.organization,
        max_retries: None,
    };
    let connection = Connection {
        is_async: true,
        settings,
        client: None,
    };
    let query = convert(args)?;
    let answer = api
        .batch(connection, BatchOperation::Retrieve(&query))
        .await
        .map_err(failed)?;
    convert(&answer)
}

pub(super) async fn search(
    client: &ProxiedClient,
    target: Target,
    mut args: RequestMap,
) -> Result<Json, GenericError> {
    let id: String = convert(&args.shift_remove("vector_store_id"))?;
    let query = convert(&args.shift_remove("query"))?;
    let fields = [
        "filters",
        "max_num_results",
        "ranking_options",
        "rewrite_query",
    ];
    args.retain(|key, _| fields.contains(&key.as_str()));
    let defaults = openai_defaults(&process_environment());
    let base = complete_url(
        target.api_base.as_deref(),
        defaults.api_bases.first().map(String::as_str),
        &Settings::default(),
        None,
    )
    .map_err(failed)?;
    let wire = search_request(&id, &query, &convert(&args)?, &base).map_err(failed)?;
    let key = target
        .api_key
        .as_ref()
        .or_else(|| defaults.api_keys.first());
    let authorization = get_auth_credentials(key)
        .map_err(failed)?
        .remove("Authorization")
        .ok_or_else(|| failed("missing API key"))?;
    let post = JsonPost {
        url: Url::parse(&wire.url).map_err(failed)?,
        authorization,
        headers: vec![("OpenAI-Beta", "assistants=v2".to_owned())],
        timeout: Duration::try_from_secs_f64(target.timeout.unwrap_or(600.0_f64))
            .map_err(failed)?,
        body: serde_json::to_vec(&wire.body).map_err(failed)?,
        body_limit: ApiLimits::default().max_json_bytes,
    };
    send(client, post).await
}

async fn send(client: &ProxiedClient, post: JsonPost) -> Result<Json, GenericError> {
    let response = client.post_json(post).await.map_err(failed)?;
    if !(200..300).contains(&response.status) {
        return Err(failed(format!(
            "vector store returned status {}",
            response.status
        )));
    }
    convert(&decode_vector_reply(ReplyKind::Search, &response.body).map_err(failed)?)
}

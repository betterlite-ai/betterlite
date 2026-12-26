use super::fields::{
    http_headers, opt_text, query_pairs, reject_remaining, secret_headers, take_map, take_text_map,
};
use super::{
    Answer, GenericError, GenericOutcome, Json, RequestMap, SessionState, Target, collect, convert,
    error::{self, EndpointError, internal},
};
use betterlite_config::sections::openai_credentials::Settings as OpenAiCredentialsSettings;
use betterlite_context::resource_config_selection::vector_stores::VectorStoresConfigTag;
use betterlite_core::api::vector_store_search::{
    error::{VectorStoreSearchError, raised_exception},
    mock::{mock_create_response, mock_search_response},
    provider::resolve_provider,
};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::vector_stores::{
    Request, complete_url,
    store::{CreateParams, Query, SearchParams, create_request, search_request},
    validate_environment,
};
use http::{HeaderMap, Method};
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeMap;
#[derive(Deserialize)]
struct Search {
    vector_store_id: String,
    query: Query,
}
struct RequestParts {
    fields: RequestMap,
    caller: BTreeMap<String, String>,
    query: Vec<(String, String)>,
}
const CREATE: &str = "name file_ids expires_after chunking_strategy metadata";
const SEARCH: &str = "vector_store_id query filters max_num_results ranking_options rewrite_query";
const KEYS: &str = "model api_key api_base timeout organization model_info specific_deployment";
pub(super) async fn call(
    state: &SessionState,
    target: Target,
    mut args: RequestMap,
    create: bool,
) -> Answer {
    for key in KEYS.split_whitespace() {
        args.shift_remove(key);
    }
    let custom = opt_text(&mut args, "custom_llm_provider")?;
    let given_mock = args
        .shift_remove("mock_response")
        .filter(|value| *value != Json::Null);
    let caller = take_text_map(&mut args, "extra_headers")?;
    let query = query_pairs(take_map(&mut args, "extra_query")?)?;
    let _extra_body = take_map(&mut args, "extra_body")?;
    let fields = collect(&mut args, if create { CREATE } else { SEARCH });
    reject_remaining(&args)?;
    if let Some(answer) = mock_answer(create, given_mock.as_ref()) {
        return Ok(GenericOutcome::Json(answer));
    }
    send(
        state,
        target,
        create,
        custom.as_deref(),
        RequestParts {
            fields,
            caller,
            query,
        },
    )
    .await
}
async fn send(
    state: &SessionState,
    target: Target,
    create: bool,
    custom: Option<&str>,
    parts: RequestParts,
) -> Answer {
    let operation = if create { "create" } else { "search" };
    let resolved =
        resolve_provider(operation, custom).map_err(|error| vector_error(&error, state))?;
    if resolved.tag != VectorStoresConfigTag::OpenAI {
        let failure = VectorStoreSearchError::Unsupported {
            operation,
            provider: resolved.provider.to_string(),
        };
        return Err(vector_error(&failure, state));
    }
    let explicit_key = target.api_key.clone();
    let deployment = target.resolve(state)?;
    let store = store_request(state, &deployment, parts.fields, create)?;
    let request = OutboundRequest {
        method: Method::POST,
        url: store.url.parse().map_err(EndpointError::from)?,
        query: parts.query,
        headers: headers(state, explicit_key, parts.caller)?,
        body: RequestBody::Json(serde_json::to_vec(&store.body).map_err(EndpointError::from)?),
        deadline: deployment.timeout,
    };
    let sent = state.client.send_buffered(request);
    let response = sent.await.map_err(internal)?;
    if response.status >= 400 {
        return Err(error::upstream(
            &response,
            &deployment.litellm_model,
            &state.redactor,
        ));
    }
    let json: Json = serde_json::from_slice(&response.body).map_err(EndpointError::from)?;
    Ok(GenericOutcome::Json(json))
}
fn mock_answer(create: bool, mock: Option<&Json>) -> Option<Json> {
    let given = mock?;
    let usable = match given {
        Json::Object(object) => create && !object.is_empty(),
        Json::List(items) => !create && !items.is_empty(),
        Json::Text(text) => !create && !text.is_empty(),
        Json::Null | Json::Bool(_) | Json::Number(_) => false,
    };
    if !usable {
        return None;
    }
    Some(if create {
        mock_create_response(Some(given))
    } else if matches!(given, Json::List(_)) {
        mock_search_response(Some(given))
    } else {
        mock_search_response(None)
    })
}
fn store_request(
    state: &SessionState,
    deployment: &ChatDeployment,
    mut fields: RequestMap,
    create: bool,
) -> Result<Request, GenericError> {
    let base = complete_url(
        Some(deployment.api_base.as_str()),
        state.globals.api_base.as_deref(),
        &OpenAiCredentialsSettings::default(),
        None,
    )
    .map_err(EndpointError::from)?;
    if create {
        let params: CreateParams = convert(&fields)?;
        return Ok(create_request(&params, &base));
    }
    let search: Search = convert(&fields)?;
    fields.shift_remove("vector_store_id");
    fields.shift_remove("query");
    let params: SearchParams = convert(&fields)?;
    let store = search_request(&search.vector_store_id, &search.query, &params, &base)
        .map_err(EndpointError::from)?;
    Ok(store)
}
fn headers(
    state: &SessionState,
    explicit_key: Option<SecretString>,
    caller: BTreeMap<String, String>,
) -> Result<HeaderMap, GenericError> {
    let globals = LiteLlmGlobals {
        api_base: state.globals.api_base.clone(),
        api_key: state.globals.api_key.clone(),
        openai_key: None,
        organization: state.defaults.organization.clone(),
    };
    let env_key = state.defaults.api_keys.first().cloned();
    let mut configured = validate_environment(BTreeMap::new(), explicit_key, globals, env_key);
    configured.extend(secret_headers(caller));
    http_headers(configured)
}
fn vector_error(error: &VectorStoreSearchError, state: &SessionState) -> GenericError {
    match raised_exception(error, &state.redactor) {
        Some(class) => GenericError::from(class),
        None => internal(error),
    }
}

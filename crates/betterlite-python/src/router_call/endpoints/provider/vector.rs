use super::{
    Answer, GenericError, GenericOutcome, Json, RequestMap, SessionState, Target, collect, convert,
    error::{self, EndpointError, internal, status},
};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_http::proxy::JsonPost;
use betterlite_openai::vector_stores::{
    Request,
    store::{CreateParams, Query, SearchParams, create_request, search_request},
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Search {
    vector_store_id: String,
    query: Query,
    #[serde(flatten)]
    params: SearchParams,
}

pub(super) async fn call(
    state: &SessionState,
    target: Target,
    mut args: RequestMap,
    create: bool,
) -> Answer {
    let deployment = target.resolve(state)?;
    let base = format!(
        "{}/vector_stores",
        deployment.api_base.trim_end_matches('/')
    );
    let authorization = deployment
        .credential()
        .ok_or_else(|| status(Some(401), String::from("missing api_key for vector store")))?;
    let extra: Option<RequestMap> = convert(&args.shift_remove("extra_body"))?;
    let request = store_request(&mut args, &base, create)?;
    let Request { url, body } = request;
    let mut fields: RequestMap = convert(&body)?;
    fields.extend(extra.unwrap_or_default());
    let post = JsonPost {
        url: url
            .parse()
            .map_err(|source| EndpointError::Invalid(Box::new(source)))?,
        authorization,
        headers: vec![("OpenAI-Beta", "assistants=v2".to_owned())],
        body: serde_json::to_vec(&fields).map_err(EndpointError::from)?,
        timeout: deployment.timeout,
        body_limit: ApiLimits::default().max_json_bytes,
    };
    let response = state.client.post_json(post).await.map_err(internal)?;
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

const CREATE: &[&str] = &[
    "name",
    "file_ids",
    "expires_after",
    "chunking_strategy",
    "metadata",
];
const SEARCH: &[&str] = &[
    "vector_store_id",
    "query",
    "filters",
    "max_num_results",
    "ranking_options",
    "rewrite_query",
];

fn store_request(args: &mut RequestMap, base: &str, create: bool) -> Result<Request, GenericError> {
    if create {
        let options = collect(args, CREATE);
        let params: CreateParams = convert(&options)?;
        Ok(create_request(&params, base))
    } else {
        let options = collect(args, SEARCH);
        let search: Search = convert(&options)?;
        search_request(&search.vector_store_id, &search.query, &search.params, base)
            .map_err(|source| GenericError::from(EndpointError::Invalid(Box::new(source))))
    }
}

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use futures_util::future::join_all;

use super::LIST;
use crate::call_setup::RequestMap;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::types::Deployment;

const DATA: &str = "data";
const FIRST_ID: &str = "first_id";
const LAST_ID: &str = "last_id";
const HAS_MORE: &str = "has_more";

// alist_batches: every deployment lists at once, and the pages merge in deployment order.
pub(super) async fn list_batches(
    executor: &dyn GenericCallExecutor,
    deployments: Vec<Deployment>,
    request: &RequestMap,
) -> Json {
    let calls = deployments
        .into_iter()
        .map(|deployment| page(executor, deployment, request));
    let pages = join_all(calls).await;
    let mut first_id = Json::Null;
    let mut last_id = Json::Null;
    let mut data = Vec::new();
    let mut has_more = false;
    for fields in pages.into_iter().flatten() {
        if matches!(first_id, Json::Null)
            && let Some(id) = fields.get(FIRST_ID)
        {
            first_id.clone_from(id);
        }
        // LiteLLM takes last_id from every page, so a later page without one clears it
        last_id = fields.get(LAST_ID).cloned().unwrap_or(Json::Null);
        if let Some(Json::List(items)) = fields.get(DATA) {
            data.extend(items.iter().cloned());
        }
        if matches!(fields.get(HAS_MORE), Some(Json::Bool(true))) {
            has_more = true;
        }
    }
    Json::Object(JsonObject::from([
        (String::from("object"), Json::Text(String::from("list"))),
        (String::from(DATA), Json::List(data)),
        (String::from(FIRST_ID), first_id),
        (String::from(LAST_ID), last_id),
        (String::from(HAS_MORE), Json::Bool(has_more)),
    ]))
}

// try_retrieve_batch: the deployment's params under the caller's kwargs; a failed call, like any answer that is not a page object, adds nothing.
async fn page(
    executor: &dyn GenericCallExecutor,
    deployment: Deployment,
    request: &RequestMap,
) -> Option<JsonObject> {
    let mut args = deployment.litellm_params;
    args.extend(request.clone());
    let call = GenericRequest {
        call_type: String::from(LIST),
        args,
        logging: None,
        caller: None,
    };
    match executor.call(call).await {
        Ok(GenericOutcome::Json(Json::Object(fields))) => Some(fields),
        Ok(GenericOutcome::Stream(mut stream)) => {
            stream.close().await;
            None
        }
        Ok(
            GenericOutcome::Json(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
            )
            | GenericOutcome::Bytes(_)
            | GenericOutcome::Http(_),
        )
        | Err(_) => None,
    }
}

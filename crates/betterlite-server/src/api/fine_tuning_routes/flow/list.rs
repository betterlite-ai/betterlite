use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::body::query::{ListQuery, Scope, decode_query};
use super::super::ports::{TuningError, list_call};
use super::failure::{Failure, raised};
use super::providers;
use super::{Flow, ROUTER_MISSING, Start, TARGET_NAMES, invalid_request};
use crate::api::fine_tuning_reply;
use crate::pre_call::key::PreCallKey;
use crate::pre_call::route_type::RouteType;

pub(crate) async fn run<K>(start: Start<'_, K>) -> Response
where
    K: PreCallKey,
{
    let query = match decode_query(&start.parts.uri, Scope::List) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    let Start {
        state,
        caller,
        key,
        parts,
        body: _incoming,
    } = start;
    let mut flow = Flow {
        state,
        principal: caller.principal,
        auth: caller.auth,
        key,
        parts,
        data: JsonMap::new(),
    };
    match list(&mut flow, &query).await {
        Ok(response) => response,
        Err(failure) => flow.refuse(failure).await,
    }
}

async fn list<K>(flow: &mut Flow<'_, K>, query: &ListQuery) -> Result<Response, Failure>
where
    K: PreCallKey,
{
    flow.pre_call(RouteType::ListFineTuningJobs).await?;
    if let Some(target) = target_name(query)? {
        return target_page(flow, target, query.after.as_deref(), query.limit).await;
    }
    let Some(provider) = query.custom_llm_provider else {
        return Err(Failure::Refused(invalid_request()));
    };
    providers::overlay(
        flow.state.providers.as_ref(),
        Some(provider.as_str()),
        &mut flow.data,
    )
    .map_err(Failure::Refused)?;
    let call =
        list_call(&flow.data, query.after.as_deref(), query.limit).map_err(Failure::Refused)?;
    let page = match flow.state.sdk.list(&call).await {
        Ok(Some(page)) => page,
        Ok(None) => return Err(Failure::Refused(invalid_request())),
        Err(error) => return Err(Failure::Refused(error)),
    };
    let headers = fine_tuning_reply::success_headers(
        flow.state.version.as_str(),
        flow.state.detailed_timing,
        flow.auth,
        &page.hidden,
    )
    .map_err(|error| Failure::Refused(raised("TypeError", error.to_string())))?;
    Ok((headers, Json(page.page)).into_response())
}

// LiteLLM splits the target on commas and keeps only a single model name
fn target_name(query: &ListQuery) -> Result<Option<&str>, Failure> {
    let Some(raw) = query
        .target_model_names
        .as_deref()
        .filter(|name| !name.is_empty())
    else {
        return Ok(None);
    };
    let names: Vec<&str> = raw.split(',').collect();
    match names.as_slice() {
        [single] => Ok(Some(*single)),
        _many => Err(Failure::Refused(TuningError::Http {
            status: 400_u16,
            detail: String::from(TARGET_NAMES),
        })),
    }
}

async fn target_page<K>(
    flow: &mut Flow<'_, K>,
    target: &str,
    after: Option<&str>,
    limit: Option<i64>,
) -> Result<Response, Failure>
where
    K: PreCallKey,
{
    let Some(executor) = flow.state.resolved.as_deref() else {
        return Err(Failure::Refused(TuningError::Http {
            status: 500_u16,
            detail: String::from(ROUTER_MISSING),
        }));
    };
    flow.data
        .insert(String::from("model"), JsonValue::String(target.to_owned()));
    let listed = executor
        .list(&flow.data, after, limit)
        .await
        .map_err(Failure::Refused)?;
    Ok(listed.map_or_else(
        || (StatusCode::OK, Json(JsonValue::Null)).into_response(),
        |page| (StatusCode::OK, Json(page)).into_response(),
    ))
}

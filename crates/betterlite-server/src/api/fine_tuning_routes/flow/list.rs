use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::body::query::{ListQuery, ReadProvider, Scope, decode_query};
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
    if let Some(target) = query
        .target_model_names
        .as_deref()
        .filter(|name| !name.is_empty())
    {
        return target_page(flow, target, query).await;
    }
    let Some(provider) = query.custom_llm_provider else {
        return Err(Failure::Refused(invalid_request()));
    };
    sdk_page(flow, provider, query).await
}

async fn target_page<K>(
    flow: &mut Flow<'_, K>,
    target: &str,
    query: &ListQuery,
) -> Result<Response, Failure>
where
    K: PreCallKey,
{
    let mut names = target.split(',');
    let Some(name) = names.next() else {
        return Err(Failure::Refused(invalid_request()));
    };
    if names.next().is_some() {
        return Err(Failure::Refused(TuningError::Http {
            status: 400_u16,
            detail: String::from(TARGET_NAMES),
        }));
    }
    let Some(executor) = flow.state.resolved.as_deref() else {
        return Err(Failure::Refused(TuningError::Http {
            status: 500_u16,
            detail: String::from(ROUTER_MISSING),
        }));
    };
    flow.data
        .insert(String::from("model"), JsonValue::String(name.to_owned()));
    let listed = executor
        .list(&flow.data, query.after.as_deref(), query.limit)
        .await
        .map_err(Failure::Refused)?;
    Ok(listed.map_or_else(
        || (StatusCode::OK, Json(JsonValue::Null)).into_response(),
        |page| (StatusCode::OK, Json(page)).into_response(),
    ))
}

async fn sdk_page<K>(
    flow: &mut Flow<'_, K>,
    provider: ReadProvider,
    query: &ListQuery,
) -> Result<Response, Failure>
where
    K: PreCallKey,
{
    providers::overlay(
        flow.state.providers.as_ref(),
        Some(provider.as_str()),
        &mut flow.data,
    )
    .map_err(Failure::Refused)?;
    let call =
        list_call(&flow.data, query.after.as_deref(), query.limit).map_err(Failure::Refused)?;
    let Some(page) = flow.state.sdk.list(&call).await.map_err(Failure::Refused)? else {
        return Err(Failure::Refused(invalid_request()));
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

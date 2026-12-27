use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::managed_resource_store::is_proxy_admin;
use betterlite_prompts::arguments::json::{Json, Object as JsonObject};
use betterlite_server_management::user_activity::query::{INT_MESSAGE, issue};
use indexmap::IndexMap;
use serde_json::Number;

use super::error::ContainerRouteError;
use super::ports::{ContainerPages, OwnedList};
use super::shared::{Guarded, success};
use super::{ContainerRoutes, LIST_ROUTE};
use crate::api::container_file_requests::{
    ContainerProcessingBody, ContainerProcessingReply, ContainerRequestData, ProviderHints,
    RequestFailure, pick_provider,
};
use crate::api::fine_tuning_reply::unauthenticated;
use crate::auth::auth_identity::AuthContext;
use crate::spend::totals::query::parse_pydantic_integer;

// list_containers' declared after, limit and order, beside dict(request.query_params), where a repeated key keeps its last value
struct ListQuery {
    params: IndexMap<String, String>,
    after: Option<String>,
    limit: Option<i64>,
}

// GET /v1/containers and /containers
pub(super) async fn list(State(routes): State<Arc<ContainerRoutes>>, request: Request) -> Response {
    let Some(caller) = request.extensions().get::<AuthContext>().cloned() else {
        return unauthenticated();
    };
    let (parts, _body) = request.into_parts();
    match listed(&routes, &parts, &caller).await {
        Ok((headers, body)) => success(headers, ContainerProcessingBody::Json(body)),
        Err(error) => error.into_response(),
    }
}

// an admin gets the client's own page unfiltered; any other caller goes through list_owned_containers
async fn listed(
    routes: &ContainerRoutes,
    request: &Parts,
    caller: &AuthContext,
) -> Result<(HeaderMap, JsonObject), ContainerRouteError> {
    let query = list_query(request.uri.query())?;
    let provider = pick_provider(&ProviderHints::from_request(request));
    let pages = ListPages {
        routes,
        request,
        caller,
        base: list_data(&query.params, &provider),
        headers: Mutex::default(),
    };
    let body = if is_proxy_admin(Some(&caller.principal)) {
        pages.fetch_page(query.after, query.limit).await?
    } else {
        let list = OwnedList {
            after: query.after.as_deref(),
            limit: query.limit,
            caller,
            provider: &provider,
        };
        routes.owners.list_owned(&pages, list).await?
    };
    let headers = pages
        .headers
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    Ok((headers, body))
}

// FastAPI validates the typed limit before the handler runs, for admins too
fn list_query(raw: Option<&str>) -> Result<ListQuery, ContainerRouteError> {
    let params: IndexMap<String, String> =
        form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let limit = params
        .get("limit")
        .map(|text| {
            parse_pydantic_integer(text).value().ok_or_else(|| {
                ContainerRouteError::Query(vec![issue("int_parsing", "limit", INT_MESSAGE)])
            })
        })
        .transpose()?;
    let after = params.get("after").cloned();
    Ok(ListQuery {
        params,
        after,
        limit,
    })
}

// the base data: query_params, the model query value, order and the pick; after and limit join per page
fn list_data(params: &IndexMap<String, String>, provider: &str) -> JsonObject {
    let query_params: JsonObject = params
        .iter()
        .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
        .collect();
    let model = params.get("model").cloned().map_or(Json::Null, Json::Text);
    let order = params.get("order").cloned().map_or(Json::Null, Json::Text);
    let mut data = JsonObject::new();
    data.insert("query_params".to_owned(), Json::Object(query_params));
    data.insert("model".to_owned(), model);
    data.insert("order".to_owned(), order);
    data.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(provider.to_owned()),
    );
    data
}

// fetch_page: a fresh copy of the base data per page, so each page is one common processing call
struct ListPages<'call> {
    routes: &'call ContainerRoutes,
    request: &'call Parts,
    caller: &'call AuthContext,
    base: JsonObject,
    headers: Mutex<HeaderMap>,
}

#[async_trait]
impl ContainerPages for ListPages<'_> {
    async fn fetch_page(
        &self,
        after: Option<String>,
        limit: Option<i64>,
    ) -> Result<JsonObject, ContainerRouteError> {
        let mut fields = self.base.clone();
        fields.insert("after".to_owned(), after.map_or(Json::Null, Json::Text));
        let page_limit = limit.map_or(Json::Null, |value| Json::Number(Number::from(value)));
        fields.insert("limit".to_owned(), page_limit);
        let data = ContainerRequestData::Json(fields);
        let guarded = Guarded {
            routes: self.routes,
            request: self.request,
            caller: self.caller,
            data: &data,
        };
        let ContainerProcessingReply { headers, body } = guarded.process(LIST_ROUTE).await?;
        self.headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(headers);
        match body {
            ContainerProcessingBody::Json(page) => Ok(page),
            ContainerProcessingBody::Bytes(_) => {
                let failure = RequestFailure::NotJson {
                    route_type: LIST_ROUTE,
                };
                Err(guarded.raise(failure).await)
            }
        }
    }
}

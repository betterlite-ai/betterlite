use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::super::body::query::{ListQuery, ReadProvider, Scope, decode_query};
use super::super::ports::{TuningError, list_call};
use super::failure::Failure;
use super::providers;
use super::{Flow, ROUTER_MISSING, Start, TARGET_NAMES, invalid_request};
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
    match flow.list(&query).await {
        Ok(response) => response,
        Err(failure) => flow.refuse(failure).await,
    }
}

impl<K: PreCallKey> Flow<'_, K> {
    async fn list(&mut self, query: &ListQuery) -> Result<Response, Failure> {
        self.pre_call(RouteType::ListFineTuningJobs).await?;
        if let Some(target) = query
            .target_model_names
            .as_deref()
            .filter(|name| !name.is_empty())
        {
            return self.target_page(target, query).await;
        }
        let Some(provider) = query.custom_llm_provider else {
            return Err(Failure::Refused(invalid_request()));
        };
        self.sdk_page(provider, query).await
    }

    async fn target_page(&mut self, target: &str, query: &ListQuery) -> Result<Response, Failure> {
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
        let Some(executor) = self.state.resolved.as_deref() else {
            return Err(Failure::Refused(TuningError::Http {
                status: 500_u16,
                detail: String::from(ROUTER_MISSING),
            }));
        };
        self.data
            .insert(String::from("model"), JsonValue::String(name.to_owned()));
        let page = executor
            .list(&self.data, query.after.as_deref(), query.limit)
            .await
            .map_err(Failure::Refused)?;
        Ok(match page {
            Some(page) => (StatusCode::OK, Json(page)).into_response(),
            None => (StatusCode::OK, Json(JsonValue::Null)).into_response(),
        })
    }

    async fn sdk_page(
        &mut self,
        provider: ReadProvider,
        query: &ListQuery,
    ) -> Result<Response, Failure> {
        providers::overlay(
            self.state.providers.as_ref(),
            Some(provider.as_str()),
            &mut self.data,
        )
        .map_err(Failure::Refused)?;
        let call =
            list_call(&self.data, query.after.as_deref(), query.limit).map_err(Failure::Refused)?;
        let Some(page) = self.state.sdk.list(&call).await.map_err(Failure::Refused)? else {
            return Err(Failure::Refused(invalid_request()));
        };
        let headers = super::super::reply::success_headers(self.state, self.auth, &page.hidden)
            .map_err(Failure::Refused)?;
        Ok((headers, Json(page.page.clone())).into_response())
    }
}

mod dispatch;
mod failure;
mod input;
mod sdk;
mod tests;
mod transport;

use std::mem::take;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_router_calls::types::{
    ContainerCallArgs, ContainerReply, ContainerRouteType,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::routes::CallType;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use tokio::sync::OnceCell;

use self::dispatch::Dispatch;
use self::failure::rejected;
use self::input::{fields, invalid, upload};
use crate::api::container_file_requests::ports::RequestProcessing;
use crate::api::container_file_requests::{
    ContainerProcessingBody, ContainerProcessingReply, ContainerRequestData, RequestFailure,
};
use crate::api::response_tail::{finish_body, header_cost, header_input};
use crate::api::vector_management_read::caller::CallerView;
use crate::app::inference::pre_call::pre_call_step;
use crate::auth::auth_identity::AuthContext;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::KeyHeaderView;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception, hook_exception};
use crate::routes::chat::call_hooks::{CallFailure, RouteHooks};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct ContainerRequests {
    server: Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    dispatch: Dispatch,
}

// The processor gets the original data back on failure, so preserve the prepared fields for the failed page.
#[derive(Clone, Default)]
pub(crate) struct FailedPage(OnceCell<Object>);

impl ContainerRequests {
    pub(crate) fn new(state: &Arc<ServerState>) -> Result<Self, DuplicateCallType> {
        let dispatch = Dispatch::new(state)?;
        let step = pre_call_step(state);
        Ok(Self {
            server: Arc::clone(state),
            step,
            dispatch,
        })
    }
}

#[async_trait]
impl RequestProcessing for ContainerRequests {
    async fn process(
        &self,
        request: &Parts,
        data: &ContainerRequestData,
        route_type: &str,
        caller: &AuthContext,
    ) -> Result<ContainerProcessingReply, PreCallFailure> {
        let route = ContainerRouteType::ALL
            .into_iter()
            .find(|kind| kind.name() == route_type)
            .ok_or_else(|| invalid("route_type"))?;
        let key = CallerView::from_principal(&caller.principal)
            .map_err(|_error| invalid("caller"))?
            .key;
        let hooks = route_type
            .parse::<CallType>()
            .ok()
            .map(|kind| RouteHooks::for_key(&self.server, key.clone(), &request.headers, kind));
        let mut call = Call {
            requests: self,
            key: &key,
            request,
            route,
            hooks,
            data: fields(data)?,
        };
        let result = Box::pin(call.process(upload(data))).await;
        if let (Err(_), Some(saved)) = (&result, request.extensions.get::<FailedPage>()) {
            drop(saved.0.set(call.data));
        }
        result
    }

    async fn handle_exception(
        &self,
        request: &Parts,
        failure: RequestFailure,
        caller: &AuthContext,
        data: &ContainerRequestData,
    ) -> ProxyException {
        let Ok(view) = CallerView::from_principal(&caller.principal) else {
            return exception("Unable to resolve the authenticated caller".to_owned(), 500);
        };
        self.failed(request, &view.key, data, failure).await
    }
}

struct Call<'call> {
    requests: &'call ContainerRequests,
    key: &'call UserAPIKeyAuth,
    request: &'call Parts,
    route: ContainerRouteType,
    hooks: Option<RouteHooks>,
    data: Object,
}

impl Call<'_> {
    async fn prepare(&mut self) -> Result<String, PreCallFailure> {
        let input = PreCallInput {
            data: take(&mut self.data),
            request: self.request,
            key: self.key,
            route_type: self
                .route
                .name()
                .parse()
                .map_err(|_error| invalid("route_type"))?,
            version: Some(VERSION),
            model: None,
            skip_guardrails: false,
        };
        let output = self.requests.step.pre_call(input).await.map_err(|error| {
            self.data = error.data;
            error.failure
        })?;
        self.data = output.data;
        Ok(output.logging.litellm_call_id)
    }

    async fn process(
        &mut self,
        file: Option<ContainerFileUpload>,
    ) -> Result<ContainerProcessingReply, PreCallFailure> {
        let id = self.prepare().await?;
        let args = ContainerCallArgs {
            fields: self.data.clone(),
            file,
        };
        let dispatch = self.requests.dispatch.execute(self.route, args);
        let answer =
            match &self.hooks {
                Some(active) => active.during(&mut self.data, &id, dispatch).await.map_err(
                    |error| match error {
                        CallFailure::Call(source) => rejected(&source),
                        CallFailure::Hook(source) => PreCallFailure::Proxy(Box::new(
                            hook_exception(source, RaisedAt::Handler),
                        )),
                    },
                )?,
                None => dispatch.await.map_err(|error| rejected(&error))?,
            };
        let mut added = HeaderMap::new();
        let (body, hidden) = match answer {
            ContainerReply::Json(value) => self.json_body(value, &mut added).await?,
            ContainerReply::Bytes(bytes) => (ContainerProcessingBody::Bytes(bytes), Object::new()),
        };
        let mut headers = self.headers(&hidden, &id)?;
        headers.extend(added);
        Ok(ContainerProcessingReply { headers, body })
    }

    async fn json_body(
        &mut self,
        mut value: JsonValue,
        added: &mut HeaderMap,
    ) -> Result<(ContainerProcessingBody, Object), PreCallFailure> {
        let metadata = value
            .as_object_mut()
            .and_then(|object| object.remove("_hidden_params"));
        let hidden = if let Some(JsonValue::Object(params)) = metadata {
            params
        } else {
            Object::new()
        };
        if let Some(active) = &self.hooks {
            value = active
                .answer(&mut self.data, value, added)
                .await
                .map_err(|error| {
                    PreCallFailure::Proxy(Box::new(hook_exception(error, RaisedAt::Handler)))
                })?;
        }
        if let JsonValue::Object(fields) = &mut value {
            finish_body(fields, &self.data);
        }
        let body = transcode(&value).map_err(|_error| invalid("reply"))?;
        Ok((ContainerProcessingBody::Json(body), hidden))
    }

    fn headers(&self, hidden: &Object, id: &str) -> Result<HeaderMap, PreCallFailure> {
        let view = KeyHeaderView::from_key(self.key).map_err(|_error| invalid("caller"))?;
        let cost = header_cost(hidden, &self.data);
        let mut input = header_input(view, Some(id), hidden, &self.data, cost);
        input.version = Some(VERSION.to_owned());
        let timing = self.requests.server.config.sections.detailed_timing;
        Ok(custom_headers(&input, timing))
    }
}

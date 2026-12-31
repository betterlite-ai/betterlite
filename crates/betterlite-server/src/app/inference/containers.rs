pub(crate) mod dispatch;
mod failure;
mod input;
mod sdk;
mod tests;

use std::mem::take;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::request::Parts;
use betterlite_auth::auth_request_policy::bytes::check_response_size;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_router_calls::types::{
    ContainerCallArgs, ContainerReply, ContainerRouteType,
};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use futures_util::TryFutureExt as _;
use futures_util::future::try_join;
use tokio::sync::OnceCell;

use self::dispatch::Dispatch;
use self::failure::{failed, rejected};
use self::input::{fields, invalid, upload};
use crate::api::container_file_requests::ports::RequestProcessing;
use crate::api::container_file_requests::{
    ContainerProcessingBody, ContainerProcessingReply, ContainerRequestData, RequestFailure,
};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::response_tail::header_cost;
use crate::api::vector_management_read::caller::CallerView;
use crate::app::inference::json_tail::{TailCall, finish_json, hooked_headers, success_headers};
use crate::app::inference::pre_call::pre_call_step;
use crate::auth::auth_identity::AuthContext;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::proxy_logging::state::route_hooks::{
    during_call_hook, post_call_success_hook, update_request_status,
};
use crate::routes::chat::call_hooks::failure::{RaisedAt, exception, hook_exception};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub(crate) struct ContainerRequests {
    server: Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    dispatch: Dispatch,
}

// The processor gets the original data back on failure, so preserve the prepared fields for the failed page.
#[derive(Clone, Default)]
pub(crate) struct FailedPage(OnceCell<(Object, LlmApiFailure)>);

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
        let mut call = Call {
            requests: self,
            key: &key,
            request,
            route,
            data: fields(data)?,
        };
        let prepared = Box::pin(call.prepare()).await;
        let result = match prepared {
            Ok(id) => Box::pin(call.run(upload(data), &id)).await,
            Err(error) => Err(LlmApiFailure::from(error)),
        };
        result.map_err(|failure| {
            let hook = ProxyHookError::from(&failure);
            if let Some(saved) = request.extensions.get::<FailedPage>() {
                drop(saved.0.set((call.data, failure)));
            }
            PreCallFailure::Proxy(Box::new(hook_exception(hook, RaisedAt::Handler)))
        })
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
        failed(&self.server, request, &view.key, data, failure).await
    }
}

struct Call<'call> {
    requests: &'call ContainerRequests,
    key: &'call UserAPIKeyAuth,
    request: &'call Parts,
    route: ContainerRouteType,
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

    async fn run(
        &mut self,
        file: Option<ContainerFileUpload>,
        id: &str,
    ) -> Result<ContainerProcessingReply, LlmApiFailure> {
        let args = ContainerCallArgs {
            fields: self.data.clone(),
            file,
        };
        let name = self.route.name();
        let kind = name
            .parse::<CallType>()
            .map_or(HookCallType::Unlisted(name), HookCallType::Known);
        let logging = &self.requests.server.shared.proxy_logging;
        let during =
            during_call_hook(logging, &mut self.data, self.key, kind).map_err(LlmApiFailure::from);
        let dispatched = self
            .requests
            .dispatch
            .execute(self.route, args, self.key)
            .map_err(|error| LlmApiFailure::from(rejected(&error)));
        let ((), answer) = try_join(Box::pin(during), Box::pin(dispatched)).await?;
        update_request_status(logging, id, RequestStatus::Success).await;
        let tail = TailCall {
            state: &self.requests.server,
            key: self.key,
            request: self.request,
            call_id: Some(id),
            version: VERSION,
        };
        match answer {
            ContainerReply::Json(value) => json_reply(&tail, &mut self.data, value).await,
            ContainerReply::Bytes(bytes) => file_content(&tail, &mut self.data, bytes).await,
        }
    }
}

async fn json_reply(
    tail: &TailCall<'_>,
    data: &mut Object,
    value: JsonValue,
) -> Result<ContainerProcessingReply, LlmApiFailure> {
    let JsonValue::Object(mut body) = value else {
        return Err(LlmApiFailure::from(invalid("reply")));
    };
    let hidden = if let Some(JsonValue::Object(params)) = body.remove("_hidden_params") {
        params
    } else {
        Object::new()
    };
    let answer = finish_json(tail, data, body, hidden).await?;
    Ok(ContainerProcessingReply {
        headers: answer.headers,
        body: ContainerProcessingBody::Json(answer.body),
    })
}

async fn file_content(
    tail: &TailCall<'_>,
    data: &mut Object,
    bytes: Vec<u8>,
) -> Result<ContainerProcessingReply, LlmApiFailure> {
    // File contents stay binary. The logging hooks only accept JSON.
    let response = post_call_success_hook(
        &tail.state.shared.proxy_logging,
        data,
        tail.key,
        JsonValue::Null,
    )
    .await?;
    let hidden = Object::new();
    let cost = header_cost(&hidden, data);
    let custom = success_headers(tail, data, &hidden, cost)?;
    let headers = hooked_headers(tail, data, &response, custom).await;
    let policy = &tail.state.config.sections.auth_request_policy;
    check_response_size(&bytes, policy.max_response_size_mb)
        .map_err(|error| LlmApiFailure::from(error.into_proxy_exception()))?;
    Ok(ContainerProcessingReply {
        headers,
        body: ContainerProcessingBody::Bytes(bytes),
    })
}

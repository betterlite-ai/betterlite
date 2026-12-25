use axum::Json;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::failure::{hook_error, raised};
use crate::api::fine_tuning_reply;
use crate::api::fine_tuning_routes::ports::{TuningError, caught};
use crate::api::proxy_endpoint_support::handle_exception_on_proxy;
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::{FailureCall, route_hooks};
use crate::state::ServerState;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const CALL_ID: &str = "litellm_call_id";

// the server, the caller and the request parts a batch route's success and failure answers read
pub(in crate::api) struct BatchReply<'call> {
    pub(in crate::api) server: &'call ServerState,
    pub(in crate::api) key: &'call UserAPIKeyAuth,
    pub(in crate::api) parts: &'call Parts,
}

impl BatchReply<'_> {
    // post_call_success_hook: what the hook answers is the body
    pub(in crate::api) async fn hooked(
        &self,
        data: &mut JsonMap,
        answer: JsonValue,
    ) -> Result<JsonValue, TuningError> {
        let logging = &self.server.shared.proxy_logging;
        route_hooks::post_call_success_hook(logging, data, self.key, answer)
            .await
            .map_err(hook_error)
    }

    // the tracked success status, then the body with the proxy's custom headers beside it
    pub(in crate::api) async fn answered(
        &self,
        data: &JsonMap,
        body: JsonValue,
        hidden: &JsonMap,
    ) -> Result<Response, TuningError> {
        let logging = &self.server.shared.proxy_logging;
        let call_id = data.get(CALL_ID).and_then(JsonValue::as_str);
        let tracked = call_id.unwrap_or_default();
        route_hooks::update_request_status(logging, tracked, RequestStatus::Success).await;
        let timing = self.server.config.sections.detailed_timing;
        let headers =
            fine_tuning_reply::success_headers(VERSION, timing, self.key, hidden, call_id)
                .map_err(|error| raised(&error, None))?;
        Ok((headers, Json(body)).into_response())
    }

    // post_call_failure_hook, then handle_exception_on_proxy's ProxyException with the request's call id
    pub(in crate::api) async fn fail(&self, error: &TuningError, mut data: JsonMap) -> Response {
        let call_id = data.get(CALL_ID).and_then(JsonValue::as_str);
        let notices = &*self.server.proxy_diagnostics.notices;
        let exception = handle_exception_on_proxy(caught(error), call_id, notices, None);
        let failure = ProxyHookError::Proxy(Box::new(exception.clone()));
        let path = self.parts.uri.path();
        let hook = FailureCall {
            request_data: &mut data,
            error: &failure,
            auth: self.key,
            key: FailureKey {
                request_route: Some(path.to_owned()),
                team_id: team_id(self.key).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route: Some(path),
            traceback: None,
            logging: None,
        };
        // the batch routes await the failure hook and raise their own exception whatever the hook answers
        let logging = &self.server.shared.proxy_logging;
        let _replacement = route_hooks::post_call_failure_hook(logging, hook).await;
        fine_tuning_reply::exception_response(&exception)
    }
}

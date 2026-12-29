use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::fallback_plans::chains::{SearchChains, restore_chains};
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_server_ops::search_call_routes::ports::{
    DispatchCall, PreCallCall, PrepareCall, SearchPipeline, SearchTeamLookup,
};
use futures_util::future::try_join;
use http::Uri;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;

use super::provider::SearchClient;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::user_router::UserRouterSource;
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::messages_call::outcome::MessagesRouting;
use crate::messages_call::steps::shared_steps;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput};
use crate::proxy_logging::adapters::rate_limited_exception;
use crate::proxy_logging::state::FailureCall;
use crate::proxy_logging::state::route_hooks::{
    during_call_hook, post_call_failure_hook, post_call_success_hook,
};
use crate::sse_error_frames::exception_detail_parts;

pub(super) struct SearchSteps {
    pub(super) users: Arc<UserRouterSource>,
    pub(super) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(super) client: Arc<SearchClient>,
    pub(super) completion: Arc<RouterCompletion>,
    pub(super) teams: Arc<dyn SearchTeamLookup>,
    pub(super) routing: Arc<dyn MessagesRouting>,
}

#[async_trait]
impl SearchPipeline for SearchSteps {
    // The production step prepares the request and runs the pre-call hook together, with the original HTTP parts.
    async fn prepare(&self, call: PrepareCall<'_>) -> Result<(), ProxyHookError> {
        let input = PreCallInput {
            data: converted(&*call.data).map_err(|class| self.failure(&class))?,
            request: call.request,
            key: call.key,
            route_type: RouteType::Search,
            version: Some(env!("CARGO_PKG_VERSION")),
            model: None,
            skip_guardrails: false,
        };
        match self.step.pre_call(input).await {
            Ok(prepared) => {
                let mut prepared_data: JsonObject =
                    converted(prepared.data).map_err(|class| self.failure(&class))?;
                restore_chains(call.data, &mut prepared_data);
                *call.data = prepared_data;
                Ok(())
            }
            Err(error) => {
                *call.data = converted(error.data).map_err(|class| self.failure(&class))?;
                Err(match error.failure {
                    PreCallFailure::Http { status, detail } => ProxyHookError::Http {
                        status,
                        detail: exception_detail_parts(&detail).0,
                    },
                    PreCallFailure::Proxy(exception) => ProxyHookError::Proxy(exception),
                    PreCallFailure::RateLimited(limited) => {
                        ProxyHookError::from(rate_limited_exception(&limited))
                    }
                })
            }
        }
    }

    async fn pre_call(&self, call: PreCallCall<'_>) -> Result<(), ProxyHookError> {
        let mock = self.client.server.config.sections.mock_testing_params;
        let data = converted(&*call.data).map_err(|class| self.failure(&class))?;
        let checked =
            shared_steps(<&str>::from(call.route_type), &data, mock.allowed).map_err(|error| {
                ProxyHookError::Http {
                    status: 400,
                    detail: error.to_string(),
                }
            })?;
        let mut routed: JsonObject = converted(checked).map_err(|class| self.failure(&class))?;
        restore_chains(call.data, &mut routed);
        *call.data = routed;
        Ok(())
    }

    async fn dispatch(&self, call: DispatchCall<'_>) -> Result<Json, ProxyHookError> {
        let mut data: JsonMap = converted(call.data).map_err(|class| self.failure(&class))?;
        let logging = &self.client.server.shared.proxy_logging;
        let kind = HookCallType::Known(call.route_type);
        let context = Context::current_with_value(SearchChains(call.data.clone()));
        let routed = self
            .route(call.data.clone(), call.key)
            .with_context(context);
        let during = during_call_hook(logging, &mut data, call.key, kind);
        let ((), body) = try_join(Box::pin(during), Box::pin(routed)).await?;
        let sent = converted(body).map_err(|class| self.failure(&class))?;
        let response = post_call_success_hook(logging, &mut data, call.key, sent).await?;
        converted(response).map_err(|class| self.failure(&class))
    }

    async fn post_call_failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut JsonObject,
        error: &ProxyHookError,
    ) -> Option<HttpException> {
        let mut fields: JsonMap = converted(&*data).unwrap_or_else(|class| {
            tracing::warn!(error = %class_message(&class), "the search failure hook received no request data");
            JsonMap::new()
        });
        let uri = fields
            .get("proxy_server_request")
            .and_then(|request| request.get("url"))
            .and_then(JsonValue::as_str)
            .and_then(|url| url.parse::<Uri>().ok());
        let route = uri.as_ref().map(Uri::path);
        let hook = FailureCall {
            request_data: &mut fields,
            error,
            auth: key,
            key: FailureKey {
                request_route: route.map(str::to_owned),
                team_id: team_id(key).map(str::to_owned),
                logged_key_metadata: JsonMap::new(),
            },
            error_type: None,
            route,
            traceback: None,
            logging: None,
        };
        post_call_failure_hook(&self.client.server.shared.proxy_logging, hook).await
    }
}

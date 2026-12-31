use axum::response::Response;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_openai::openai_base_config::Object;

use super::Call;
use super::projection::{self, FailureReply};
use crate::api::vector_file_routes::failure::detail_response;
use crate::api::vector_search_routes::router_port::dispatch::{
    router_failure, router_for, take_user_config,
};
use crate::messages_call::merge_overrides;
use crate::messages_call::plan::route_input;
use crate::messages_call::steps::mock_params_disallowed;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallOutput;

impl Call<'_> {
    pub(super) async fn route(
        &self,
        route: RouteType,
        prepared: &PreCallOutput,
        fields: &mut Object,
    ) -> Option<Response> {
        let sections = &self.state.server.config.sections;
        if let Err(error) = mock_params_disallowed(fields, sections.mock_testing_params.allowed) {
            return Some(detail_response(400, &error.to_string()));
        }
        let input = route_input(
            <&str>::from(route),
            fields,
            auth_is_proxy_admin(self.key),
            None,
        );
        if route != RouteType::VectorStoreUpdate {
            if !input.has_api_key_or_base.0 && !input.has_user_config.0 {
                merge_overrides(fields);
            }
            return None;
        }
        let config = take_user_config(fields);
        let router = match router_for(self.state, self.key, config).await {
            Ok(router) => router?,
            Err(refusal) => return Some(detail_response(refusal.status(), &refusal.to_string())),
        };
        let result = router.update(fields, &input).await?;
        let reply = FailureReply {
            state: self.state,
            key: self.key,
            id: &prepared.logging.litellm_call_id,
        };
        Some(match result {
            Ok(body) => projection::success(self.state, self.key, route, prepared, body),
            Err(error) => router_failure(&reply, self.request, &error),
        })
    }
}

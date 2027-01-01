use async_trait::async_trait;
use axum::http::request::Parts;
use betterlite_core::api::container_router_calls::types::ContainerRouteType;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_prompts::arguments::json::Json;

use crate::api::container_file_requests::ports::RequestProcessing;
use crate::api::container_file_requests::{
    ContainerProcessingReply, ContainerRequestData, RequestFailure,
};
use crate::app::inference::containers::ContainerRequests;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::failure::PreCallFailure;

pub(super) struct FileProcessing(pub(super) ContainerRequests);

#[async_trait]
impl RequestProcessing for FileProcessing {
    async fn process(
        &self,
        request: &Parts,
        data: &ContainerRequestData,
        route_type: &str,
        caller: &AuthContext,
    ) -> Result<ContainerProcessingReply, PreCallFailure> {
        // The SDK's limit field takes an integer. Its query overlay keeps the proxy's exact strings and order.
        if route_type == ContainerRouteType::ListFiles.name()
            && let ContainerRequestData::Json(fields) = data
            && fields.contains_key("limit")
        {
            let mut args = fields.clone();
            let query = ["limit", "order"]
                .into_iter()
                .filter_map(|name| args.shift_remove_entry(name))
                .collect();
            args.insert("extra_query".to_owned(), Json::Object(query));
            let list = ContainerRequestData::Json(args);
            return self.0.process(request, &list, route_type, caller).await;
        }
        self.0.process(request, data, route_type, caller).await
    }

    async fn handle_exception(
        &self,
        request: &Parts,
        failure: RequestFailure,
        caller: &AuthContext,
        data: &ContainerRequestData,
    ) -> ProxyException {
        self.0
            .handle_exception(request, failure, caller, data)
            .await
    }
}

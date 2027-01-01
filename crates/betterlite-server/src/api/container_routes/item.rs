use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::Method;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::container_ownership::ContainerForwardingParams;
use betterlite_prompts::arguments::json::{Json, Object as JsonObject};

use super::error::ContainerRouteError;
use super::shared::{Guarded, success};
use super::{ContainerRoutes, DELETE_ROUTE, RETRIEVE_ROUTE};
use crate::api::container_file_requests::{
    ContainerProcessingReply, ContainerRequestData, ProviderHints, pick_provider,
};
use crate::api::fine_tuning_reply::unauthenticated;
use crate::auth::auth_identity::AuthContext;

// one container on both prefixes: retrieve_container answers GET and delete_container answers DELETE
pub(super) async fn item(
    State(routes): State<Arc<ContainerRoutes>>,
    Path(container_id): Path<String>,
    request: Request,
) -> Response {
    let Some(caller) = request.extensions().get::<AuthContext>().cloned() else {
        return unauthenticated();
    };
    let route_type = if request.method() == Method::DELETE {
        DELETE_ROUTE
    } else {
        RETRIEVE_ROUTE
    };
    let (parts, _body) = request.into_parts();
    let target = Target {
        routes: &routes,
        request: &parts,
        caller: &caller,
    };
    match target.forwarded(&container_id, route_type).await {
        Ok(ContainerProcessingReply { headers, body }) => success(headers, body),
        Err(error) => error.into_response(),
    }
}

struct Target<'call> {
    routes: &'call ContainerRoutes,
    request: &'call Parts,
    caller: &'call AuthContext,
}

impl Target<'_> {
    // the access check and the forwarding lookup run before the guarded section, so a denial is a plain detail body
    async fn forwarded(
        &self,
        container_id: &str,
        route_type: &str,
    ) -> Result<ContainerProcessingReply, ContainerRouteError> {
        let provider = pick_provider(&ProviderHints::from_request(self.request));
        let access = &self.routes.access;
        let identity = access
            .check_access(container_id, self.caller, &provider)
            .await?;
        let forwarding = access
            .forwarding_params(
                container_id,
                &identity.original_container_id,
                &identity.custom_llm_provider,
            )
            .await?;
        let data = ContainerRequestData::Json(item_data(forwarding));
        let guarded = Guarded {
            routes: self.routes,
            request: self.request,
            caller: self.caller,
            data: &data,
        };
        guarded.process(route_type).await
    }
}

// {"container_id": <path>} updated with the forwarding values, which replace the id and add model_id when one was found
fn item_data(forwarding: ContainerForwardingParams) -> JsonObject {
    let mut data = JsonObject::new();
    data.insert(
        "container_id".to_owned(),
        Json::Text(forwarding.container_id),
    );
    data.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(forwarding.custom_llm_provider),
    );
    if let Some(model_id) = forwarding.model_id {
        data.insert("model_id".to_owned(), Json::Text(model_id));
    }
    data
}

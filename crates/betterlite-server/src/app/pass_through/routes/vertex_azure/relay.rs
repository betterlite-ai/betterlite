use std::mem;
use std::sync::Arc;

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::rewrite::Authorized;
use crate::app::pass_through::routes::deps::RequestRoutes;
use crate::app::pass_through::routes::deps::adapters::factory_parts;
use crate::pass_through_lifecycle::handler::{PassThroughHandler, PassThroughReply};
use crate::pass_through_lifecycle::request_prep::types::{IncomingRequest, PassThroughArgs};
use crate::passthrough_route_factory::ports::PassThroughRelay;
use crate::passthrough_route_factory::state::{PassThroughState, set_passthrough_state};
use crate::passthrough_route_factory::{
    EndpointCall, EndpointDeps, PassThroughRouteParams, create_endpoint,
};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;

pub(super) struct ProviderRoutes {
    pub(super) routes: Arc<RequestRoutes>,
}

#[async_trait]
impl PassThroughRoutes for ProviderRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        let extensions = call.request.extensions_mut();
        let Some(authorized) = extensions.remove::<Authorized>() else {
            return self.routes.call_route(params, call).await;
        };
        // Apply the client limit only to the input. The authorized name and outbound boundary can both grow.
        let Some(form) = authorized.form else {
            set_passthrough_state(
                extensions,
                PassThroughState {
                    custom_body: Some(json_payload(authorized.parsed)),
                    raw_body: None,
                    deployment_model_info: None,
                },
            );
            return self.routes.call_route(params, call).await;
        };
        let (routes, held) = self.routes.bound(extensions)?;
        let (handler, parts) = factory_parts(routes);
        let relay = Arc::new(MultipartRelay { handler, form });
        let endpoint = create_endpoint(EndpointDeps { relay, parts }, params);
        let response = endpoint.call(call).await?;
        Ok(held.attach(response))
    }
}

// A custom body selects the payload, but only the managed index can select its collection.
fn json_payload(mut parsed: JsonObject) -> JsonMap {
    let nested = parsed
        .get_mut("custom_body")
        .and_then(JsonValue::as_object_mut)
        .filter(|fields| !fields.is_empty())
        .map(mem::take);
    if let Some(mut payload) = nested
        && let Some(name) = parsed.remove("collectionName")
    {
        payload.insert("collectionName".to_owned(), name);
        return payload;
    }
    parsed.into_iter().collect()
}

struct MultipartRelay {
    handler: Arc<PassThroughHandler>,
    form: FormParts,
}

#[async_trait]
impl PassThroughRelay for MultipartRelay {
    async fn relay(
        &self,
        args: &PassThroughArgs,
        request: &IncomingRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PassThroughReply, Box<ProxyException>> {
        // Only the shared upstream sender should choose a boundary and encode the approved parts.
        let mut incoming = request.clone();
        incoming.body.form = Some(self.form.clone());
        self.handler.handle(args, &incoming, auth).await
    }
}

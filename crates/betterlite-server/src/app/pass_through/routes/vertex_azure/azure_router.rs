use std::sync::Arc;

use async_trait::async_trait;
use axum::body::HttpBody as _;
use axum::response::Response;
use betterlite_config::sections::assistant_keepalive;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_server_passthrough::passthrough_azure_milvus::{AzureRelayCall, AzureRouterPort};

use crate::api::proxy_endpoint_support::{ModelNameCatalog, is_known_model};
use crate::app::pass_through::llm_pipeline::router_hop::RouterHop;
use crate::first_byte_sse::{ProducedResponse, StreamedResponse, open_sse_before_first_byte};
use crate::pass_through_lifecycle::handler::keepalive::CommentPingKeepalive;
use crate::passthrough_route_helpers::models::models_served_by_group;
use crate::passthrough_route_helpers::router_relay::{
    RouterRelayCall, RouterRelayDeps, relay_router_model,
};
use crate::router_views::RouterViews;
use crate::saml_entrypoints::error::internal_error;
use crate::sse_error_frames::SseFailure;

const SSE_MEDIA_TYPE: &str = "text/event-stream";

// llm_router for the Azure routes: the router installed at the call answers the catalog questions, and B8640's hop relays
pub(super) struct AzureRouter {
    pub(super) hop: Arc<RouterHop>,
    pub(super) views: Arc<RouterViews>,
    pub(super) keepalive: assistant_keepalive::Settings,
}

impl AzureRouter {
    fn with_lookup<Read, Answer>(&self, read: Read) -> Option<Answer>
    where
        Read: for<'lookup> FnOnce(&CatalogLookup<'lookup>) -> Answer,
    {
        let view = self.views.current()?;
        let snapshot = view.router.catalog_snapshot();
        let indexes = view.router.indexes_snapshot();
        let queries = view.router.catalog_queries(&snapshot, &indexes);
        Some(read(&queries.lookup))
    }
}

#[async_trait]
impl AzureRouterPort for AzureRouter {
    // is_passthrough_request_using_router_model: a failed lookup answers False
    fn uses_router_model(&self, model: &str) -> bool {
        let known = self.with_lookup(|lookup| {
            let catalog: &dyn ModelNameCatalog = lookup;
            is_known_model(Some(model), Some(catalog))
        });
        matches!(known, Some(Ok(true)))
    }

    // is_passthrough_request_streaming: only a literal true carries the flag
    fn is_streaming(&self, body: &JsonObject) -> bool {
        matches!(body.get("stream"), Some(JsonValue::Bool(true)))
    }

    fn models_served_by_group(&self, model: &str) -> Vec<String> {
        match self.with_lookup(|lookup| models_served_by_group(lookup, model)) {
            Some(Ok(served)) => served.into_iter().collect(),
            Some(Err(error)) => {
                tracing::warn!(%error, "the Azure router-model group lookup failed");
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    // open_sse_before_first_byte(_relay_azure_router_model(...)); the route passes no ping interval for a buffered call
    async fn relay(&self, mut call: AzureRelayCall) -> Response {
        let ping_interval_seconds = call.ping_interval_seconds.take();
        let hop = Arc::clone(&self.hop);
        let settings = self.keepalive.clone();
        let produced = async move {
            let answer = Box::pin(relay_answer(&hop, &settings, call)).await;
            // _relay_late_response frames a body that is not a StreamingResponse, and only a buffered body knows its size
            let produced = if answer.body().size_hint().exact().is_some() {
                ProducedResponse::Plain(answer)
            } else {
                ProducedResponse::Streaming(StreamedResponse::relayed(answer, "Azure pass-through"))
            };
            Ok::<ProducedResponse, SseFailure>(produced)
        };
        match Box::pin(open_sse_before_first_byte(
            produced,
            ping_interval_seconds,
            SSE_MEDIA_TYPE,
            None,
        ))
        .await
        {
            Ok(response) => response,
            Err(failure) => {
                tracing::error!(
                    ?failure,
                    "the Azure router-model relay could not open its stream"
                );
                internal_error()
            }
        }
    }
}

// _relay_azure_router_model: the router hop answers the call for its model and endpoint
async fn relay_answer(
    hop: &RouterHop,
    settings: &assistant_keepalive::Settings,
    call: AzureRelayCall,
) -> Response {
    let AzureRelayCall {
        model,
        endpoint,
        request,
        body,
        streaming,
        key,
        ..
    } = call;
    let deps = RouterRelayDeps {
        router: hop,
        keepalive: &CommentPingKeepalive,
        settings,
    };
    let relay = RouterRelayCall {
        model: &model,
        endpoint: &endpoint,
        request,
        body: &body,
        streaming,
        auth: &key,
    };
    relay_router_model(&deps, relay).await
}

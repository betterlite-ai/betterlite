mod entries;
mod studio;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::video_router_calls::calls::VideoRouterCalls;
use betterlite_core::api::video_router_calls::route::VideoRouteView;
use betterlite_core::api::video_router_calls::types::VideoCallKind;
use betterlite_core::operation::video_content::{Direct, VideoContentRequest};
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_video::executor::{VideoEntries, video_executors};
use betterlite_sdk::router_video::{GenericDispatch, RouterVideo};
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use thiserror::Error;

use self::entries::Entry;
use self::studio::Providers;
use super::router_calls::error::RouterCallsError;
use super::router_calls::{CallExecutors, router_calls};
use crate::app::pass_through::llm_pipeline::views::RouteViews;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub(crate) enum VideoRuntimeError {
    #[error("video router construction failed: {0}")]
    Router(#[source] Box<RouterCallsError>),
}

#[derive(Clone)]
pub(crate) struct VideoRuntime {
    generic: Arc<RouterGeneric>,
    handle: Arc<RouterHandle>,
    pub(crate) view: Arc<dyn VideoRouteView + Send + Sync>,
}

impl VideoRuntime {
    pub(crate) fn build(state: &Arc<ServerState>) -> Result<Option<Self>, VideoRuntimeError> {
        let handle = &state.shared.router;
        if handle.get().is_none() {
            return Ok(None);
        }
        let calls =
            router_calls(state).map_err(|error| VideoRuntimeError::Router(Box::new(error)))?;
        let view = RouteViews {
            views: Arc::clone(&state.shared.router_views),
        };
        Ok(Some(Self {
            generic: calls.generic,
            handle: Arc::clone(handle),
            view: Arc::new(view),
        }))
    }

    pub(crate) fn resolve(&self, id: &str) -> Result<Option<String>, LookupError> {
        let Some(router) = self.handle.get() else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        router
            .catalog_queries(&snapshot)
            .lookup
            .resolve_model_name(Some(id))
    }

    pub(crate) fn bind(&self, sdk: VideoSession) -> Arc<dyn VideoRouterCalls> {
        let bound = Bound {
            generic: Arc::clone(&self.generic),
            sdk,
        };
        Arc::new(RouterVideo {
            generic: Arc::new(bound),
        })
    }
}

pub(crate) fn jobs(
    state: &Arc<ServerState>,
    runtime: Option<&VideoRuntime>,
    request: &mut VideoContentRequest,
) {
    request.direct = Arc::new(Providers {
        state: Arc::clone(state),
        other: Arc::clone(&request.direct),
    });
    if let Some(active) = runtime {
        request.view = Some(Arc::clone(&active.view));
        request.router = Some(active.bind(VideoSession::Jobs(Arc::clone(&request.direct))));
    }
}

#[derive(Clone)]
pub(crate) enum VideoSession {
    Jobs(Arc<dyn Direct>),
    Selected(Arc<dyn VideoRouterCalls>),
}

// The SDK carries request logging state, which must stay outside the generic call's JSON arguments.
struct Bound {
    generic: Arc<RouterGeneric>,
    sdk: VideoSession,
}

#[async_trait]
impl GenericDispatch for Bound {
    async fn dispatch(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let context = Context::current_with_value(self.sdk.clone());
        self.generic
            .dispatch(call_type, request)
            .with_context(context)
            .await
    }
}

pub(super) fn executors() -> CallExecutors {
    let entry = |kind| Arc::new(Entry(kind));
    video_executors(VideoEntries {
        generation: entry(VideoCallKind::Generation),
        list: entry(VideoCallKind::List),
        status: entry(VideoCallKind::Status),
        content: entry(VideoCallKind::Content),
        remix: entry(VideoCallKind::Remix),
        create_character: entry(VideoCallKind::CreateCharacter),
        get_character: entry(VideoCallKind::GetCharacter),
        edit: entry(VideoCallKind::Edit),
        extension: entry(VideoCallKind::Extension),
    })
}

pub(crate) mod deployment;
mod entries;
mod studio;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::video_router_calls::calls::VideoRouterCalls;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::api::video_router_calls::types::VideoCallKind;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels as _;
use betterlite_core::dispatch::video_content::has_api_key_or_base;
use betterlite_core::operation::video_content::{Direct, VideoContentRequest};
use betterlite_error::error::{ErrorClass, ErrorContext, details::ApiDetails};
use betterlite_models::decisions::Json;
use betterlite_openai::videos::VideoOptions;
use betterlite_router::deployment_credentials::selection::is_deployment_blocked;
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
use crate::api::video_edit_extension_routes::EditSession;
use crate::app::pass_through::llm_pipeline::views::RouteViews;
use crate::state::ServerState;

#[derive(Debug, Error)]
pub(crate) enum VideoRuntimeError {
    #[error("video router construction failed: {0}")]
    Router(#[source] Box<RouterCallsError>),
}

#[derive(Clone)]
pub(crate) struct VideoRuntime {
    generic: Arc<RouterGeneric>,
    pub(crate) view: Arc<RouteViews>,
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
            view: Arc::new(view),
        }))
    }

    pub(crate) fn resolve(&self, id: &str) -> Result<Option<String>, LookupError> {
        let Some(router) = self.view.views.handle.get() else {
            return Ok(None);
        };
        let snapshot = router.catalog_snapshot();
        router
            .catalog_queries(&snapshot)
            .lookup
            .resolve_model_name(Some(id))
    }

    pub(crate) fn bind(
        &self,
        sdk: VideoSession,
        fields: &VideoOptions,
        team: Option<&str>,
    ) -> Arc<dyn VideoRouterCalls> {
        let bound = Bound {
            runtime: self.clone(),
            team: team.map(str::to_owned),
            credentials: has_api_key_or_base(fields),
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
        request.view = Some(Arc::<RouteViews>::clone(&active.view));
        let sdk = VideoSession::Jobs(Arc::clone(&request.direct));
        request.router = Some(active.bind(sdk, &request.fields, request.team_id.as_deref()));
    }
}

#[derive(Clone)]
pub(crate) enum VideoSession {
    Jobs(Arc<dyn Direct>),
    Selected(Arc<dyn VideoRouterCalls>),
    Edits(EditSession),
}

// The SDK carries request logging state, which must stay outside the generic call's JSON arguments.
struct Bound {
    runtime: VideoRuntime,
    sdk: VideoSession,
    credentials: bool,
    team: Option<String>,
}

impl Bound {
    // The proxy rejects fully paused groups before selection, except on its credential shortcut.
    fn admission(&self, model: &str) -> Result<(), GenericError> {
        let view = &self.runtime.view;
        let status = if !self.credentials && view.all_blocked(model, self.team.as_deref()) {
            403
        } else {
            if view.model_names_has(model) {
                return Ok(());
            }
            let Some(router) = view.views.handle.get() else {
                return Ok(());
            };
            let snapshot = router.catalog_snapshot();
            let queries = router.catalog_queries(&snapshot);
            let Ok(Some(row)) = queries.lookup.get_deployment(model) else {
                return Ok(());
            };
            if !is_deployment_blocked(row) {
                return Ok(());
            }
            503
        };
        let context = ErrorContext {
            message: format!("No active deployment for {model}"),
            model: Some(model.to_owned()),
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        };
        Err(GenericError::from(ErrorClass::Api(Box::new(ApiDetails {
            context,
            status,
        }))))
    }
}

#[async_trait]
impl GenericDispatch for Bound {
    async fn dispatch(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        if let Some(Json::Text(model)) = request.get("model") {
            self.admission(model)?;
        }
        let context = Context::current_with_value(self.sdk.clone());
        self.runtime
            .generic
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

pub(crate) mod deployment;
mod entries;
pub(crate) mod log;
pub(crate) mod studio;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::video_router_calls::calls::VideoRouterCalls;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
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
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_video::executor::{VideoEntries, VideoEntry, video_executors};
use betterlite_sdk::router_video::{GenericDispatch, RouterVideo};
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use thiserror::Error;

use self::entries::Entry;
use super::router_calls::error::RouterCallsError;
use super::router_calls::{CallExecutors, router_calls};
use crate::api::video_character_routes::sdk::Calls as CharacterCalls;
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
            .catalog_queries(&snapshot, &router.indexes_snapshot())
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
        Arc::new(RouterVideo::new(Arc::new(bound)))
    }

    pub(crate) fn bind_jobs(&self, request: &mut VideoContentRequest) {
        request.view = Some(Arc::<RouteViews>::clone(&self.view));
        let sdk = VideoSession::Jobs(Arc::clone(&request.direct));
        request.router = Some(self.bind(sdk, &request.fields, request.team_id.as_deref()));
    }
}

#[derive(Clone)]
pub(crate) enum VideoSession {
    Jobs(Arc<dyn Direct>),
    Characters(Arc<CharacterCalls>),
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
            let indexes = router.indexes_snapshot();
            let queries = router.catalog_queries(&snapshot, &indexes);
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
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        if let Some(Json::Text(model)) = request.get("model") {
            self.admission(model)?;
        }
        let context = Context::current_with_value(self.sdk.clone());
        self.runtime
            .generic
            .dispatch(call_type, request, scope)
            .with_context(context)
            .await
    }
}

struct SessionEntry {
    kind: VideoCallKind,
    sdk: Arc<dyn VideoEntry>,
}

#[async_trait]
impl VideoEntry for SessionEntry {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        self.call_with_headers(args)
            .await
            .map_err(|error| error.class())
    }

    async fn call_with_headers(&self, args: VideoCallArgs) -> Result<VideoReply, GenericError> {
        // Only HTTP handlers bind a request session. Standalone router calls use the shared SDK.
        if Context::current().get::<VideoSession>().is_some() {
            Entry(self.kind).call(args).await
        } else {
            self.sdk.call_with_headers(args).await
        }
    }
}

pub(super) fn executors(entries: VideoEntries) -> CallExecutors {
    let entry = |kind, sdk| Arc::new(SessionEntry { kind, sdk });
    video_executors(VideoEntries {
        generation: entry(VideoCallKind::Generation, entries.generation),
        list: entry(VideoCallKind::List, entries.list),
        status: entry(VideoCallKind::Status, entries.status),
        content: entry(VideoCallKind::Content, entries.content),
        remix: entry(VideoCallKind::Remix, entries.remix),
        create_character: entry(VideoCallKind::CreateCharacter, entries.create_character),
        get_character: entry(VideoCallKind::GetCharacter, entries.get_character),
        edit: entry(VideoCallKind::Edit, entries.edit),
        extension: entry(VideoCallKind::Extension, entries.extension),
    })
}

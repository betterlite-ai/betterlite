pub(crate) mod deployment;
mod entries;
pub(crate) mod log;
pub(crate) mod studio;
pub(crate) mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, readers::team_id};
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_core::api::video_router_calls::calls::VideoRouterCalls;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::api::video_router_calls::types::VideoCallKind;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels as _;
use betterlite_core::dispatch::video_content::has_api_key_or_base;
use betterlite_core::operation::video_content::{Direct, VideoContentRequest};
use betterlite_error::error::{ErrorClass, ErrorContext, details::ApiDetails};
use betterlite_models::decisions::Json;
use betterlite_openai::videos::VideoOptions;
use betterlite_router::deployment_catalog::scope::{across_teams, all_deployments};
use betterlite_router::deployment_credentials::selection::is_deployment_blocked;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_video::executor::VideoCallExecutor;
use betterlite_sdk::router_video::{GenericDispatch, RouterVideo};
use thiserror::Error;

use self::entries::Entry;
use super::router_calls::error::RouterCallsError;
use super::router_calls::router_calls;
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
        key: &UserAPIKeyAuth,
    ) -> Arc<dyn VideoRouterCalls> {
        let bound = Bound {
            runtime: self.clone(),
            team: team_id(key).map(str::to_owned),
            credentials: has_api_key_or_base(fields),
            sdk,
        };
        Arc::new(RouterVideo {
            generic: Arc::new(bound),
            scope: AttemptScope {
                caller: Some(Arc::new(key.clone())),
                logging: None,
            },
        })
    }

    pub(crate) fn bind_jobs(&self, request: &mut VideoContentRequest, key: &UserAPIKeyAuth) {
        request.view = Some(Arc::<RouteViews>::clone(&self.view));
        let sdk = VideoSession::Jobs(Arc::clone(&request.direct));
        request.router = Some(self.bind(sdk, &request.fields, key));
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
        Err(unavailable(model, status))
    }
}

enum Access {
    Team(String),
    Admin,
    Unscoped,
}

impl Access {
    // The generic selector accepts a group name, while the proxy view preserves the public name.
    fn select_group(&self, view: &RouteViews, model: &mut String) -> Result<(), GenericError> {
        if !view.team_public_model_names_has(model) {
            return Ok(());
        }
        let Some(router) = view.views.handle.get() else {
            return Ok(());
        };
        let catalog = router.catalog_snapshot();
        let rows = match self {
            Self::Team(team) => all_deployments(&catalog, model, Some(team)),
            Self::Admin if !view.model_names_has(model) => {
                across_teams(&catalog, model).map_err(|error| plain_error(&error.to_string()))?
            }
            Self::Admin | Self::Unscoped => return Ok(()),
        };
        if let Some(row) = rows.first() {
            model.clone_from(&row.model_name);
        }
        Ok(())
    }
}

fn unavailable(model: &str, status: u16) -> GenericError {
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
    GenericError::from(ErrorClass::Api(Box::new(ApiDetails { context, status })))
}

#[async_trait]
impl GenericDispatch for Bound {
    async fn dispatch(
        &self,
        kind: VideoCallKind,
        mut request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        let access = match &self.team {
            Some(team) => Access::Team(team.clone()),
            None if scope.caller.as_deref().is_some_and(auth_is_proxy_admin) => Access::Admin,
            None => Access::Unscoped,
        };
        if let Some(Json::Text(model)) = request.get_mut("model") {
            self.admission(model)?;
            access.select_group(&self.runtime.view, model)?;
        }
        let executor = VideoCallExecutor {
            kind,
            entry: Arc::new(Entry {
                access,
                kind,
                session: self.sdk.clone(),
            }),
        };
        let call = GenericRequest {
            call_type: kind.name().to_owned(),
            args: request,
            logging: scope.logging.clone(),
            caller: scope.caller.clone(),
        };
        self.runtime
            .generic
            .generic_call_with_fallbacks(Arc::new(executor), None, call)
            .await
    }
}

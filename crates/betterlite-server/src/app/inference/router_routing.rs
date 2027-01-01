pub mod agents;
pub(crate) mod audio;
pub mod batch;
pub mod completion;
pub mod failure;
pub(crate) mod images;
pub(crate) mod realtime;
pub(crate) mod responses;
pub(crate) mod single;
mod target;
mod tests;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::prometheus::failure::RequestedModelCatalog as _;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream};
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;

use self::failure::{class_failure, stream_failure};
use self::target::RouterTarget;
use self::{agents::AgentRoute, completion::CompletionCall};
use crate::api::image_routes::provider::{EDIT, GENERATE};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::RouterCalls;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;
use crate::stream_chunks::StreamItem;

const A2A_PREFIX: &str = "a2a/";
const HIDDEN_PARAMS: &str = "_hidden_params";
const SPECIFIC_DEPLOYMENT: &str = "specific_deployment";

// the route types route_request hands the router's call type table, each under the call type router.py registers for it (the interactions: router.py L2190-L2197)
const TABLE_CALL_TYPES: [(&str, &str); 19] = [
    ("aresponses", "aresponses"),
    ("aget_responses", "aget_responses"),
    ("adelete_responses", "adelete_responses"),
    ("acancel_responses", "acancel_responses"),
    ("alist_input_items", "alist_input_items"),
    ("amoderation", "moderation"),
    ("arealtime_calls", "arealtime_calls"),
    (
        "acreate_realtime_client_secret",
        "acreate_realtime_client_secret",
    ),
    (
        "acreate_realtime_transcription_session",
        "acreate_realtime_transcription_session",
    ),
    ("avector_store_file_create", "avector_store_file_create"),
    ("avector_store_file_list", "avector_store_file_list"),
    ("avector_store_file_retrieve", "avector_store_file_retrieve"),
    ("avector_store_file_content", "avector_store_file_content"),
    ("avector_store_file_update", "avector_store_file_update"),
    ("avector_store_file_delete", "avector_store_file_delete"),
    ("acreate_interaction", "acreate_interaction"),
    ("aget_interaction", "aget_interaction"),
    ("adelete_interaction", "adelete_interaction"),
    ("acancel_interaction", "acancel_interaction"),
];

#[must_use]
pub fn table_call_type(route_type: &str) -> Option<&'static str> {
    TABLE_CALL_TYPES
        .into_iter()
        .find(|(route, _call_type)| *route == route_type)
        .map(|(_route, call_type)| call_type)
}

struct RouterRouting {
    route_type: &'static str,
    views: RouterViews,
    target: RouterTarget,
    completion: Option<CompletionCall>,
    agents: Option<AgentRoute>,
    single: Option<Arc<single::Single>>,
}

// route_request's llm_router branch for one route type; every fact reads the router the handle holds now, so a reload reaches the next call
#[must_use]
pub fn router_routing(
    route_type: &'static str,
    router: Arc<RouterHandle>,
    generic: Arc<RouterGeneric>,
) -> Arc<dyn MessagesRouting> {
    Arc::new(RouterRouting {
        route_type,
        views: RouterViews { handle: router },
        target: RouterTarget::Generic(generic),
        completion: None,
        agents: None,
        single: None,
    })
}

// router_routing over all of a router's calls: a route type the call type table owns goes there, any other to the generic call
#[must_use]
pub fn calls_routing(
    route_type: &'static str,
    router: Arc<RouterHandle>,
    calls: &RouterCalls,
) -> Arc<dyn MessagesRouting> {
    let Some(call_type) = table_call_type(route_type) else {
        return router_routing(route_type, router, Arc::clone(&calls.generic));
    };
    table_target(route_type, call_type, router, calls, None)
}

// calls_routing for a route whose attempts carry the authenticated caller to the executor
#[must_use]
pub fn caller_routing(
    route_type: &'static str,
    router: Arc<RouterHandle>,
    calls: &RouterCalls,
    caller: Arc<UserAPIKeyAuth>,
) -> Arc<dyn MessagesRouting> {
    let Some(call_type) = table_call_type(route_type) else {
        return router_routing(route_type, router, Arc::clone(&calls.generic));
    };
    table_target(route_type, call_type, router, calls, Some(caller))
}

fn table_target(
    route_type: &'static str,
    call_type: &'static str,
    router: Arc<RouterHandle>,
    calls: &RouterCalls,
    caller: Option<Arc<UserAPIKeyAuth>>,
) -> Arc<dyn MessagesRouting> {
    let target = RouterTarget::Table {
        call_type,
        call_types: Arc::clone(&calls.call_types),
        caller,
    };
    Arc::new(RouterRouting {
        route_type,
        views: RouterViews { handle: router },
        target,
        completion: None,
        agents: None,
        single: None,
    })
}

#[async_trait]
impl MessagesRouting for RouterRouting {
    fn all_blocked(&self, model: &str, team_id: Option<&str>) -> bool {
        BlockedModels::all_blocked(&self.views, model, team_id)
    }

    fn map_team_model(&self, model: Option<&str>, team_id: &str) -> Option<String> {
        let router = self.views.handle.get()?;
        let snapshot = router.catalog_snapshot();
        router
            .catalog_queries(&snapshot, &router.indexes_snapshot())
            .map_team_model(model, team_id)
            .inspect_err(|error| tracing::warn!(%error, "the team model lookup failed"))
            .ok()
            .flatten()
    }

    fn is_recognized_model(&self, model: &str) -> bool {
        self.views
            .current()
            .is_some_and(|view| view.is_recognized_model(model))
    }

    fn model_names_has(&self, model: &str) -> bool {
        self.views
            .handle
            .get()
            .is_some_and(|router| router.catalog_snapshot().model_names.contains(model))
    }

    fn team_public_model_names_has(&self, model: &str) -> bool {
        self.views.handle.get().is_some_and(|router| {
            router
                .catalog_snapshot()
                .team_public_model_names()
                .contains(model)
        })
    }

    // router_settings.router_general_settings is not a config key betterlite reads, so RouterGeneralSettings keeps its False default
    fn pass_through_all_models(&self) -> bool {
        false
    }

    // the proxy never sets default_deployment (router.py comments it out), and add_pattern registers exactly the starred model names
    fn has_default_or_pattern(&self) -> bool {
        self.views.handle.get().is_some_and(|router| {
            router
                .catalog_snapshot()
                .model_names
                .iter()
                .any(|name| name.contains('*'))
        })
    }

    fn is_deployment_name(&self, model: &str) -> bool {
        self.views.handle.get().is_some_and(|router| {
            router
                .catalog_snapshot()
                .deployment_names
                .iter()
                .any(|name| name == model)
        })
    }

    async fn route_call(
        &self,
        data: JsonMap,
        specific_deployment: bool,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        if let Some(single) = &self.single {
            return single.call(data, specific_deployment).await;
        }
        let mut request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        if let ("acompletion", Some(call)) = (self.route_type, &self.completion) {
            return call.route(request, specific_deployment, logging).await;
        }
        if specific_deployment {
            request.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Bool(true));
        }
        let scope = AttemptScope {
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: match (&self.agents, self.route_type) {
                (Some(agents), GENERATE | EDIT) => agents.key.clone().map(Arc::new),
                _ => None,
            },
        };
        self.dispatch(request, &scope).await
    }

    async fn a2a_agent(&self, data: JsonMap) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        Box::pin(self.agent_call(data)).await
    }
}

// What the router's callable returned, in the shape the messages steps answer
pub(crate) fn routed(outcome: GenericOutcome) -> Result<MessagesOutcome, MessagesCallError> {
    match outcome {
        GenericOutcome::Json(Json::Object(mut fields)) => {
            let hidden = take_hidden_params(&mut fields);
            Ok(MessagesOutcome::Message {
                body: converted(fields).map_err(|class| class_failure(&class))?,
                hidden: converted(hidden).map_err(|class| class_failure(&class))?,
            })
        }
        GenericOutcome::Stream(source) => {
            let hidden =
                converted(source.hidden_params()).map_err(|class| class_failure(&class))?;
            Ok(MessagesOutcome::Stream {
                source: SharedSource {
                    items: stream_items(source),
                    snapshot: None,
                    buffered: None,
                },
                hidden,
            })
        }
        GenericOutcome::Json(
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_),
        )
        | GenericOutcome::Bytes(_)
        | GenericOutcome::Http(_) => Err(class_failure(&plain_error(
            "the router answered with neither a JSON object nor a stream",
        ))),
    }
}

// get_hidden_params_dict: the response object's _hidden_params, taken off the body the route sends; any other value carries none
#[must_use]
pub fn take_hidden_params(fields: &mut HiddenParams) -> HiddenParams {
    match fields.shift_remove(HIDDEN_PARAMS) {
        Some(Json::Object(params)) => params,
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            HiddenParams::new()
        }
    }
}

// The router stream's chunks as raw bytes; a failed read ends the stream with its text
pub(crate) fn stream_items(reader: Box<dyn GenericStream>) -> ItemStream {
    stream::unfold(Some(reader), |state| async move {
        let mut current = state?;
        match current.next_chunk().await {
            Ok(Some(chunk)) => Some((Ok(StreamItem::Bytes(Bytes::from(chunk))), Some(current))),
            Ok(None) => None,
            Err(error) => Some((Err(stream_failure(error.to_string())), None)),
        }
    })
    .boxed()
}

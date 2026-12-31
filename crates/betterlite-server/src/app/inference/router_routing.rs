pub mod agents;
pub mod completion;
pub mod failure;
pub mod target;
mod tests;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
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

use self::agents::AgentRoute;
use self::completion::{CompletionCall, completion_outcome};
use self::failure::{class_failure, generic_failure, router_failure, stream_failure};
use self::target::RouterTarget;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::RouterCalls;
use crate::keepalive_interval::DeploymentLookup;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;
use crate::stream_chunks::StreamItem;

const A2A_PREFIX: &str = "a2a/";
const ACOMPLETION: &str = "acompletion";
const HIDDEN_PARAMS: &str = "_hidden_params";
const SPECIFIC_DEPLOYMENT: &str = "specific_deployment";

// the route types route_request hands the router's call type table, each under the call type router.py registers for it
const TABLE_CALL_TYPES: [(&str, &str); 5] = [
    ("aget_responses", "aget_responses"),
    ("adelete_responses", "adelete_responses"),
    ("acancel_responses", "acancel_responses"),
    ("alist_input_items", "alist_input_items"),
    ("amoderation", "moderation"),
];

#[must_use]
pub fn table_call_type(route_type: &str) -> Option<&'static str> {
    TABLE_CALL_TYPES
        .into_iter()
        .find(|(route, _call_type)| *route == route_type)
        .map(|(_route, call_type)| call_type)
}

pub struct RouterRouting {
    pub route_type: &'static str,
    pub views: RouterViews,
    pub target: RouterTarget,
    // Router.acompletion with the caller's key; without it acompletion goes to the generic dispatch too
    pub completion: Option<CompletionCall>,
    // route_a2a_agent_request's registry, gate and bridge; without them an a2a/ model is refused
    pub agents: Option<AgentRoute>,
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
    let call_types = Arc::clone(&calls.call_types);
    let views = RouterViews { handle: router };
    let target = RouterTarget::Table {
        call_type,
        call_types,
    };
    Arc::new(RouterRouting {
        route_type,
        views,
        target,
        completion: None,
        agents: None,
    })
}

impl DeploymentLookup for RouterRouting {
    fn deployments_for(&self, model_name: &str) -> Vec<JsonValue> {
        self.views
            .current()
            .map_or_else(Vec::new, |view| view.deployments_for(model_name))
    }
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
        let mut request: RequestMap = converted(data).map_err(|class| class_failure(&class))?;
        if specific_deployment {
            let specific = if self.route_type == ACOMPLETION && self.completion.is_some() {
                request
                    .get("model")
                    .cloned()
                    .ok_or(MessagesCallError::MissingModel)?
            } else {
                Json::Bool(true)
            };
            request.insert(SPECIFIC_DEPLOYMENT.to_owned(), specific);
        }
        let handle = logging.map(|state| LoggingHandle {
            state,
            correlation: Arc::default(),
            deferred: Arc::default(),
        });
        // getattr(llm_router, route_type): Router.acompletion is its own method, every other call type is the generic dispatch
        if let (ACOMPLETION, Some(completion)) = (self.route_type, &self.completion) {
            let call =
                completion
                    .router
                    .acompletion(request, handle.as_ref(), completion.caller.as_ref());
            let answer = Box::pin(call).await.map_err(router_failure)?;
            return completion_outcome(answer, &completion.tasks, &completion.redactor);
        }
        let scope = AttemptScope {
            logging: handle,
            caller: None,
        };
        let outcome = self.dispatch(request, &scope).await;
        routed(outcome.map_err(generic_failure)?)
    }

    async fn a2a_agent(&self, data: JsonMap) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        let model = data.get("model").and_then(JsonValue::as_str)?;
        if !model.starts_with(A2A_PREFIX) {
            return None;
        }
        let Some(agents) = &self.agents else {
            return Some(Err(class_failure(&plain_error(&format!(
                "A2A agent routing has no agent registry on this route, so the model {model} has no agent to answer it"
            )))));
        };
        Box::pin(agents.route(self.route_type, data)).await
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
fn stream_items(reader: Box<dyn GenericStream>) -> ItemStream {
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

pub mod failure;
mod tests;

use std::sync::{Arc, Mutex};

use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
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
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use opentelemetry::{Context, context::FutureExt as _};

use self::failure::{class_failure, generic_failure, stream_failure};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::user_router::UserRouterSource;
use crate::keepalive_interval::DeploymentLookup;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::messages_call::steps::shared_steps;
use crate::messages_call::{Context as Refusal, MessagesCallError};
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;
use crate::shared_stream::call::SharedSource;
use crate::sse_data_generator::types::ItemStream;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

const A2A_PREFIX: &str = "a2a/";
const HIDDEN_PARAMS: &str = "_hidden_params";
const SPECIFIC_DEPLOYMENT: &str = "specific_deployment";

struct RouterRouting {
    route_type: &'static str,
    views: RouterViews,
    target: Target,
}

enum Target {
    Generic(Arc<RouterGeneric>),
    Responses(Arc<RouterCallTypes>, AttemptScope),
}

pub(crate) fn responses_routing(
    handle: Arc<RouterHandle>,
    table: Arc<RouterCallTypes>,
    scope: AttemptScope,
) -> Arc<dyn MessagesRouting> {
    Arc::new(RouterRouting {
        route_type: CALL_TYPE,
        views: RouterViews { handle },
        target: Target::Responses(table, scope),
    })
}

type Routed = Result<MessagesOutcome, MessagesCallError>;

// MessagesCallSteps returns UserConfig after it checks explicit credentials and validates the request.
pub(crate) async fn user_responses(
    server: &Arc<ServerState>,
    scope: AttemptScope,
    source: &JsonMap,
) -> Routed {
    let mock = server.config.sections.mock_testing_params;
    let mut data = shared_steps(CALL_TYPE, source, mock.allowed)?;
    let document = data
        .remove("user_config")
        .ok_or(MessagesCallError::UserConfig)?;
    let config = converted(document).map_err(|class| class_failure(&class))?;
    let users = UserRouterSource {
        state: Arc::clone(server),
    };
    let user = users
        .build_for_call(config)
        .await
        .map_err(|error| Refusal {
            status: error.status(),
            message: error.to_string(),
        })?;
    let routing = responses_routing(user.router, Arc::clone(&user.calls.call_types), scope);
    routing.route_call(data, false, None).await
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
        target: Target::Generic(generic),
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
            request.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Bool(true));
        }
        let outcome = match &self.target {
            Target::Generic(generic) => {
                let scope = AttemptScope {
                    logging: logging.map(|state| LoggingHandle {
                        state,
                        correlation: Arc::default(),
                        deferred: Arc::default(),
                    }),
                    caller: None,
                };
                generic
                    .dispatch_generic_call_type(self.route_type, request, &scope)
                    .await
            }
            Target::Responses(table, scope) => {
                let context = Context::current_with_value(scope.clone());
                table.call(CALL_TYPE, request).with_context(context).await
            }
        }
        .map_err(generic_failure)?;
        routed(outcome, self.route_type == CALL_TYPE).await
    }

    // B4788 builds route_a2a_agent_request; until then an a2a/ model never reaches the router
    async fn a2a_agent(&self, data: JsonMap) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        let model = data.get("model").and_then(JsonValue::as_str)?;
        model.starts_with(A2A_PREFIX).then(|| {
            Err(class_failure(&plain_error(&format!(
                "A2A agent routing is not built yet, so the model {model} has no agent to answer it"
            ))))
        })
    }
}

// What the router's callable returned, in the shape the messages steps answer
pub(crate) async fn routed(outcome: GenericOutcome, prefetch: bool) -> Routed {
    match outcome {
        GenericOutcome::Json(Json::Object(mut fields)) => {
            let hidden = take_hidden_params(&mut fields);
            Ok(MessagesOutcome::Message {
                body: converted(fields).map_err(|class| class_failure(&class))?,
                hidden: converted(hidden).map_err(|class| class_failure(&class))?,
            })
        }
        GenericOutcome::Stream(source) => {
            let (items, params) = opened(source, prefetch).await;
            let hidden = converted(params).map_err(|class| class_failure(&class))?;
            Ok(MessagesOutcome::Stream {
                source: SharedSource {
                    items,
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

async fn opened(mut source: Box<dyn GenericStream>, peek: bool) -> (ItemStream, HiddenParams) {
    // The first pull can adopt another attempt. Read the wrapper's headers only after adoption.
    let first = if peek {
        source.next_chunk().await.transpose().map(|item| {
            item.map(|bytes| StreamItem::Bytes(Bytes::from(bytes)))
                .map_err(|error| stream_failure(error.to_string()))
        })
    } else {
        None
    };
    let hidden = source.hidden_params();
    let items = if peek && !matches!(first, Some(Ok(_))) {
        stream::iter(first).boxed()
    } else {
        stream::iter(first).chain(stream_items(source)).boxed()
    };
    (items, hidden)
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

pub mod failure;
mod tests;

use std::sync::{Arc, Mutex};

use crate::api::audio_routes::calls::text_field;
use crate::app::inference::router_calls::audio_executors::{SPEECH, TRANSCRIPTION};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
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
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;

use self::failure::{audio_failure, class_failure, generic_failure, stream_failure};
use crate::app::inference::google_sdk_call::converted;
use crate::keepalive_interval::DeploymentLookup;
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

struct RouterRouting {
    route_type: &'static str,
    views: RouterViews,
    calls: Calls,
    caller: Option<Arc<UserAPIKeyAuth>>,
}

enum Calls {
    Generic(Arc<RouterGeneric>),
    Audio(Arc<RouterSingleCalls>),
}

pub(crate) fn audio_routing(
    route_type: &'static str,
    handle: &Arc<RouterHandle>,
    single: &Arc<RouterSingleCalls>,
    caller: Option<Arc<UserAPIKeyAuth>>,
    replan: bool,
) -> Option<Arc<dyn MessagesRouting>> {
    if !replan {
        handle.get()?;
    }
    Some(Arc::new(RouterRouting {
        route_type,
        views: RouterViews {
            handle: Arc::clone(handle),
        },
        calls: Calls::Audio(Arc::clone(single)),
        caller,
    }))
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
        calls: Calls::Generic(generic),
        caller: None,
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
        let scope = AttemptScope {
            logging: logging.map(|state| LoggingHandle {
                state,
                correlation: Arc::default(),
                deferred: Arc::default(),
            }),
            caller: self.caller.clone(),
        };
        let generic = match &self.calls {
            Calls::Generic(generic) => generic,
            Calls::Audio(single) => {
                let route = self.route_type;
                return audio(single, route, request, specific_deployment, &scope).await;
            }
        };
        if specific_deployment {
            request.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Bool(true));
        }
        let outcome = generic
            .dispatch_generic_call_type(self.route_type, request, &scope)
            .await
            .map_err(generic_failure)?;
        routed(outcome)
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

async fn audio(
    single: &RouterSingleCalls,
    route: &str,
    mut data: RequestMap,
    specific: bool,
    scope: &AttemptScope,
) -> Result<MessagesOutcome, MessagesCallError> {
    let missing = |field: &str| class_failure(&plain_error(&format!("missing audio {field}")));
    let model = text_field(&data, "model")
        .ok_or_else(|| missing("model"))?
        .to_owned();
    if specific {
        data.insert(SPECIFIC_DEPLOYMENT.to_owned(), Json::Text(model.clone()));
    }
    let input = text_field(&data, "input").map(str::to_owned);
    let voice = text_field(&data, "voice").map(str::to_owned);
    let call = match route {
        SPEECH => AsyncCall::Speech {
            input: input.as_deref().ok_or_else(|| missing("input"))?,
            voice: voice.as_deref(),
        },
        TRANSCRIPTION => {
            AsyncCall::Transcription(data.shift_remove("file").ok_or_else(|| missing("file"))?)
        }
        _ => return Err(missing("route type")),
    };
    let answer = single
        .async_call(&model, call, data, scope)
        .await
        .map_err(audio_failure)?;
    let AsyncAnswer::Response(body) = answer else {
        return Err(class_failure(&plain_error(
            "unexpected audio router stream",
        )));
    };
    routed(GenericOutcome::Json(*body))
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

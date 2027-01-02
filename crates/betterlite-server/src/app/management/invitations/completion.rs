mod reply;

use std::fmt::Display;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::completion_chat_bridge::{ChatEndpoint, chat_endpoint};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::router_core::headers;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::types::{AsyncAnswer, Deployment};

use self::reply::Shape;
use crate::api::realtime_secret_routes::call::logging_state;
use crate::api::vector_management_read::caller::CallerView;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::RouterCalls;
use crate::app::inference::router_routing::completion::completion_outcome;
use crate::app::inference::router_routing::realtime::request_calls;
use crate::app::inference::router_routing::selection::row_deployment;
use crate::invitation_routes::state::{QueueAnswer, QueueCompletion};
use crate::messages_call::outcome::MessagesOutcome;
use crate::routing::router_weights::strip_untrusted_root_controls;
use crate::sse_data_generator::types::StreamSource;
use crate::state::ServerState;

// what the call began with, which the served row's shape is read from once it answers
struct Served<'call> {
    calls: &'call RouterCalls,
    catalog: &'call Arc<DeploymentCatalog>,
    model: &'call str,
}

pub(super) struct ScheduledChat {
    pub(super) state: Arc<ServerState>,
    pub(super) registry: JSONProviderRegistry,
}

impl ScheduledChat {
    // the reply shape of the row the router served, found by the hidden model_id its attempt stamped in the catalog the call began with, so a row removed mid-call keeps its shape
    fn served_shape(&self, served: &Served<'_>, hidden: &JsonMap) -> Result<Shape, ErrorClass> {
        let id = hidden
            .get("model_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let current = self
            .state
            .shared
            .router
            .get()
            .map(|router| router.catalog_snapshot());
        let catalogs = [Some(Arc::clone(served.catalog)), current];
        let row = catalogs
            .iter()
            .flatten()
            .find_map(|catalog| catalog.models.get(*catalog.id_index.get(id)?))
            .ok_or_else(|| self.failure(&format!("the served deployment {id} left the router")))?;
        let deployment = Deployment {
            model_name: row.model_name.clone(),
            litellm_params: row.litellm_params.clone(),
            model_info: row.model_info.clone(),
        };
        let request = RequestMap::from([("model".to_owned(), Json::Text(served.model.to_owned()))]);
        let resolved = row_deployment(&self.state, served.calls, &deployment, &request)
            .map_err(|error| self.failure(&error))?;
        Ok(self.prepare(&resolved))
    }

    fn prepare(&self, deployment: &ChatDeployment) -> Shape {
        let model_cost = &self.state.executor.model_cost;
        let sets = model_cost.model_sets(&model_cost.load());
        match chat_endpoint(deployment, &sets.openai_text_completion) {
            ChatEndpoint::Text { convert: false } => Shape::Text,
            ChatEndpoint::Text { convert: true } => Shape::Generated,
            ChatEndpoint::Chat => reply::chat_shape(
                deployment,
                &self.state.executor.mock,
                &self.registry,
                self.state
                    .config
                    .sections
                    .openai_provider
                    .experimental_handler,
            ),
        }
    }

    // Router.acompletion over the body without the scheduler's priority, as schedule_acompletion hands it on
    async fn call(
        &self,
        caller: &Principal,
        data: &JsonMap,
        stream: bool,
    ) -> Result<QueueAnswer, ErrorClass> {
        let Some(router) = self.state.shared.router.get() else {
            return Err(self.failure(CommonProxyErrors::NoLlmRouter.as_str()));
        };
        let catalog = router.catalog_snapshot();
        let calls = request_calls(&self.state)
            .await
            .map_err(|error| self.failure(&error))?;
        let key = CallerView::from_principal(caller)
            .map_err(|error| self.failure(&error))?
            .key;
        let mut request: RequestMap = converted(data)?;
        request.shift_remove("priority");
        strip_untrusted_root_controls(&mut request);
        request.insert("stream".to_owned(), Json::Bool(stream));
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .unwrap_or_default();
        let initial = logging_state(&self.state, model, "acompletion", &request)
            .map_err(|failure| self.failure(&failure.message))?;
        let handle = LoggingHandle {
            state: Arc::new(Mutex::new(initial)),
            correlation: Arc::default(),
            deferred: Arc::default(),
        };
        let completion = calls
            .completion
            .acompletion(request, Some(&handle), Some(&key));
        let answer = Box::pin(completion).await.map_err(|error| error.class)?;
        self.queue_answer(&calls, &catalog, model, answer)
    }

    fn queue_answer(
        &self,
        calls: &RouterCalls,
        catalog: &Arc<DeploymentCatalog>,
        model: &str,
        answer: AsyncAnswer,
    ) -> Result<QueueAnswer, ErrorClass> {
        let tracker = &self.state.shared.http.tracker;
        let outcome = completion_outcome(answer, tracker, &self.state.redactor)
            .map_err(|error| self.failure(&error))?;
        match outcome {
            MessagesOutcome::Message { body, hidden } => {
                let served = Served {
                    calls,
                    catalog,
                    model,
                };
                let shape = self.served_shape(&served, &hidden)?;
                let mut object: JsonObject = converted(body)?;
                reply::restore_fields(&mut object, shape);
                Ok(QueueAnswer {
                    response: headers::Response::Object(object),
                    stream: None,
                })
            }
            MessagesOutcome::Stream { source, hidden } => Ok(QueueAnswer {
                response: headers::Response::Stream,
                stream: Some(StreamSource {
                    items: source.items,
                    hidden: converted(hidden)?,
                    snapshot: source.snapshot,
                }),
            }),
        }
    }

    fn failure<E>(&self, error: &E) -> ErrorClass
    where
        E: Display + ?Sized,
    {
        let message = self
            .state
            .executor
            .redactor
            .redact_internal_details(&error.to_string());
        ErrorClass::Unclassified(Box::new(ErrorContext {
            message,
            model: None,
            provider: None,
            num_retries: None,
            max_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        }))
    }
}

#[async_trait]
impl QueueCompletion for ScheduledChat {
    fn healthy_deployments(&self, model: &str) -> usize {
        let Some(router) = self.state.shared.router.get() else {
            return 0;
        };
        let catalog = router.catalog_snapshot();
        catalog.name_index.get(model).map_or(0, Vec::len)
    }

    async fn complete(
        &self,
        caller: &Principal,
        data: &JsonMap,
        stream: bool,
    ) -> Result<QueueAnswer, Box<ErrorClass>> {
        if self.state.shared.router.get().is_none() {
            return Err(Box::new(
                self.failure(CommonProxyErrors::NoLlmRouter.as_str()),
            ));
        }
        Box::pin(self.call(caller, data, stream))
            .await
            .map_err(Box::new)
    }
}

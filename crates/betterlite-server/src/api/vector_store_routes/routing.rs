use std::sync::{Arc, Mutex, PoisonError};

use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::state::LoggingHandle;

use super::Call;
use super::executor::Action;
use super::provider::Provider;
use super::reply::{Failure, Reply};
use super::sdk::{Arguments, prepare};
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::api::vector_search_routes::router_port::StoreContext;
use crate::api::vector_search_routes::router_port::dispatch::router_for;
use crate::api::vector_search_routes::router_port::store::route_store;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallOutput;

impl Call<'_> {
    // route_request after the pre-call: an update's user_config router, then the proxy router, then the SDK
    pub(super) async fn execute<Source>(
        &self,
        action: Action,
        mut prepared: PreCallOutput,
        source: Source,
    ) -> Response
    where
        Source: ClientSource<Client: WriteTransport>,
    {
        let (fields, user_config) = match prepare(self, action, &prepared) {
            Ok(split) => split,
            Err(response) => return *response,
        };
        let router = match router_for(self.state, self.key, user_config).await {
            Ok(router) => router,
            Err(refusal) => return detail_response(refusal.status(), &refusal.to_string()),
        };
        let logging = Arc::new(Mutex::new(prepared.logging));
        let routed = match router {
            Some(router) => {
                let context = StoreContext {
                    caller: Arc::new(self.key.clone()),
                    logging: LoggingHandle {
                        state: Arc::clone(&logging),
                        correlation: Arc::default(),
                        deferred: Arc::default(),
                    },
                };
                let call = route_store(router.as_ref(), action, context, &prepared.data, &fields);
                Box::pin(call).await
            }
            None => None,
        };
        let reply = if let Some(result) = routed {
            Reply::Routed(result)
        } else {
            match Box::pin(self.direct(action, fields, source, &logging)).await {
                Ok(result) => Reply::Direct(result),
                Err(refused) => return *refused,
            }
        };
        let Some(owned) = Arc::into_inner(logging) else {
            return internal_error();
        };
        prepared.logging = owned.into_inner().unwrap_or_else(PoisonError::into_inner);
        reply.respond(self, RouteType::from(action), &prepared)
    }

    // the SDK call itself; a credential the registry refuses answers 400 before any provider request
    async fn direct<Source>(
        &self,
        action: Action,
        fields: Object,
        source: Source,
        logging: &Mutex<LoggingState>,
    ) -> Result<Result<Json, Failure>, Box<Response>>
    where
        Source: ClientSource<Client: WriteTransport>,
    {
        let provider = Provider {
            server: &self.state.server,
            source,
        };
        let args = match Arguments::bind(self.stores, action, JsonValue::Object(fields)) {
            Ok(Ok(args)) => args,
            Ok(Err(failure)) => return Ok(Err(failure)),
            Err(error) => return Err(Box::new(detail_response(400, &error.to_string()))),
        };
        Ok(Box::pin(args.invoke(&provider, action, logging)).await)
    }
}

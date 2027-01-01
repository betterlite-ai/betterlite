use std::fmt::Display;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use chrono::{DateTime, FixedOffset, Local, Utc};

use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::SdkBlockingTarget;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::failure_hook::ports::Clock;
use crate::health_readiness::callback_listing::CallbackEntry;
use crate::health_services::mock_requests::{MockRequest, MockRequests};
use crate::health_services::service_probes::{CallbackSource, ServiceTestError};
use crate::health_services::service_routes::{HealthServicesState, health_services_routes};
use crate::state::ServerState;

mod alerts;
mod checks;

use self::alerts::Alerts;

pub(super) fn router(server: &Arc<ServerState>) -> axum::Router {
    let config = &server.config;
    let shared = &server.shared;
    let callbacks: Arc<dyn CallbackSource> = Arc::new(Callbacks(Arc::clone(&shared.callbacks)));
    let state = HealthServicesState {
        mock: Arc::new(MockCompletion::new(server)),
        checks: Arc::new(checks::Checks::new(config, shared)),
        alerts: Arc::new(Alerts {
            shared: Arc::clone(&shared.proxy_logging),
            database: shared.db.as_ref().map(Arc::clone),
            tasks: shared.http.tracker.clone(),
        }),
        callbacks,
        clock: Arc::new(LocalClock),
        settings: config.sections.health_services.clone(),
        alerting: config.sections.alert_settings.alerting.clone(),
    };
    health_services_routes(state)
}

struct MockCompletion {
    ports: Result<CompletionPorts, ServiceTestError>,
}

struct CompletionPorts {
    target: SdkBlockingTarget,
    logging: OwnCallLogging,
}

impl MockCompletion {
    fn new(server: &Arc<ServerState>) -> Self {
        let ports = Client::from_server(server)
            .map_err(service_error)
            .and_then(|client| {
                let logging = OwnCallLogging::for_server(server).map_err(service_error)?;
                Ok(CompletionPorts {
                    target: SdkBlockingTarget {
                        client: Arc::new(client),
                    },
                    logging,
                })
            });
        Self { ports }
    }
}

#[async_trait]
impl MockRequests for MockCompletion {
    async fn send_mock_request(&self, request: &MockRequest) -> Result<(), ServiceTestError> {
        let ports = self.ports.as_ref().map_err(Clone::clone)?;
        let messages = request
            .messages
            .iter()
            .map(|message| {
                Json::Object(RequestMap::from([
                    (String::from("role"), Json::Text(message.role.to_owned())),
                    (
                        String::from("content"),
                        Json::Text(message.content.to_owned()),
                    ),
                ]))
            })
            .collect();
        let mut arguments = RequestMap::from([
            (String::from("model"), Json::Text(request.model.to_owned())),
            (String::from("messages"), Json::List(messages)),
            (String::from("user"), Json::Text(request.user.to_owned())),
            (
                String::from("mock_response"),
                Json::Text(request.mock_response.to_owned()),
            ),
        ]);
        let logging = ports
            .logging
            .start_dispatch(&mut arguments)
            .map_err(service_error)?;
        let outcome = ports
            .target
            .call(arguments, Some(&logging))
            .await
            .map_err(service_error)?;
        let CallOutcome::Response(reply) = outcome else {
            return Err(ServiceTestError {
                message: String::from("the mock completion returned a stream"),
            });
        };
        ports.logging.served(
            &logging,
            SuccessResult::Chat(reply),
            Utc::now().fixed_offset(),
        );
        Ok(())
    }
}

struct Callbacks(Arc<RwLock<CallbackRegistry>>);

impl CallbackSource for Callbacks {
    fn success_callback_entries(&self) -> Vec<CallbackEntry> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .list_identities(CallbackList::Success)
            .iter()
            .cloned()
            .map(CallbackEntry::Registered)
            .collect()
    }
}

fn service_error<Source: Display>(source: Source) -> ServiceTestError {
    ServiceTestError {
        message: source.to_string(),
    }
}

struct LocalClock;

impl Clock for LocalClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Local::now().fixed_offset()
    }
}
